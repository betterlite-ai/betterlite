#![cfg(test)]

use super::support::{SLOTS, args, environment, guard};
use super::{Options, PromptSecurity, SetupError};
use crate::generic_guardrail_contracts::StreamingTransformMode;
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_registry::classes::ClassBuildError;
use crate::unified_dispatch::flags::STREAMING_TRANSFORM_MODE;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use reqwest::Client;
use rstest::rstest;
use std::collections::BTreeMap;
use std::time::Duration;

#[test]
fn defaults_and_polling() {
    let built = guard();
    assert_eq!(
        built.streaming_transform_mode,
        StreamingTransformMode::BlockOnly
    );
    let settings = built.files.settings;
    assert_eq!(settings.max_poll_attempts, 30);
    assert_eq!(settings.poll_interval, Duration::from_secs(2));
    assert_eq!(settings.request_timeout, Duration::from_secs(600));
    assert_eq!(settings.file_sanitization_timeout, Duration::from_secs(30));
    assert!(settings.fail_open);
    assert!(settings.block_on_file_modify);
    assert_eq!(built.user, None);
    assert_eq!(built.system_prompt, None);
}

#[test]
fn streaming_attributes_defaults() {
    let built = guard();
    assert_eq!(
        built.streaming_attributes(),
        BTreeMap::from([(
            STREAMING_TRANSFORM_MODE.to_owned(),
            GuardrailValue::Text("block_only".to_owned()),
        )])
    );
}

#[test]
fn streaming_attributes_configured() {
    let mut config = args();
    config.streaming_transform_mode = Some(StreamingTransformMode::IncrementalDiff);
    let built = PromptSecurity::new(
        &config,
        Options::default(),
        &environment(),
        Client::default(),
        SLOTS,
    )
    .unwrap();
    assert_eq!(
        built.streaming_attributes(),
        BTreeMap::from([(
            STREAMING_TRANSFORM_MODE.to_owned(),
            GuardrailValue::Text("incremental_diff".to_owned()),
        )])
    );
}

#[test]
fn independent_timeouts_and_flags() {
    let mut config = args();
    config.timeout = Some(0.5_f64);
    config.streaming_transform_mode = Some(StreamingTransformMode::IncrementalDiff);
    config.file_sanitization_fail_open = Some(false);
    config.block_on_file_modify = Some(false);
    let options = Options {
        user: None,
        system_prompt: None,
        check_tool_results: None,
        file_sanitization_timeout: Some(Duration::ZERO),
    };
    let built =
        PromptSecurity::new(&config, options, &environment(), Client::default(), SLOTS).unwrap();
    assert_eq!(
        built.streaming_transform_mode,
        StreamingTransformMode::IncrementalDiff
    );
    let settings = built.files.settings;
    assert_eq!(settings.request_timeout, Duration::from_millis(500));
    assert_eq!(settings.file_sanitization_timeout, Duration::ZERO);
    assert!(!settings.fail_open);
    assert!(!settings.block_on_file_modify);
}

#[rstest]
#[case::negative(-1.0_f64)]
#[case::nan(f64::NAN)]
#[case::infinite(f64::INFINITY)]
#[case::out_of_range(f64::MAX)]
fn rejects_invalid_timeout_at_startup(#[case] timeout: f64) {
    let mut config = args();
    config.timeout = Some(timeout);
    let Err(error) = PromptSecurity::new(
        &config,
        Options::default(),
        &environment(),
        Client::default(),
        SLOTS,
    ) else {
        panic!("invalid timeout accepted");
    };
    assert!(matches!(error, SetupError::Timeout(_)));
    assert!(ClassBuildError::from(error).skips_startup());
}
