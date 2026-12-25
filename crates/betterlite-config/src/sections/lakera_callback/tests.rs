#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::ExposeSecret;

use crate::loader::ConfigLoader;
use crate::sections::guardrail_params::error::GuardrailParamsError;
use crate::sections::guardrail_params::mode::LitellmParamsMode;
use crate::sections::guardrail_params::records::LakeraCategoryThresholds;
use crate::sections::lakera_callback::{LakeraCallbackParams, ModerationCheck, decode_args};

const EVERY_KEY: &str = "callback_settings:\n  lakera_prompt_injection:\n    moderation_check: pre_call\n    category_thresholds:\n      jailbreak: 0.5\n      prompt_injection: 0.7\n    api_base: http://lakera.local\n    api_key: sk-lakera\n    guardrail_name: lakera-legacy\n    event_hook: pre_call\n    default_on: true\n    unknown_key: ignored\n";

fn decoded(source: &str) -> Result<LakeraCallbackParams, GuardrailParamsError> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    decode_args(
        config
            .sections
            .hook_callback_args
            .args
            .get("lakera_prompt_injection"),
    )
}

#[test]
fn loaded_lakera_callback_config() {
    let params = decoded(EVERY_KEY).unwrap();
    assert_eq!(params.moderation_check, ModerationCheck::PreCall);
    assert_eq!(
        params.category_thresholds,
        Some(LakeraCategoryThresholds {
            prompt_injection: Some(0.7),
            jailbreak: Some(0.5),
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
    let params = decoded(source).unwrap();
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
    let Err(GuardrailParamsError::InvalidField { field }) = decoded(&source) else {
        panic!("the wrong value type decodes");
    };
    assert_eq!(field, key);
}
