use std::sync::Arc;

use rstest::rstest;

use super::{configured_hooks, state_with};
use crate::app::callbacks::hooks::HookError;
use crate::app::callbacks::hooks::presidio::BuildError;

const BOTH_PATHS: &str = "callback_settings:\n  presidio:\n    presidio_score_thresholds:\n      PERSON: 0.4\n    presidio_analyzer_api_base: http://analyzer.test\n    presidio_anonymizer_api_base: http://anonymizer.test\nlitellm_settings:\n  callbacks: [presidio]\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        default_on: true\n        callback_args:\n          presidio:\n            presidio_analyzer_api_base: http://legacy-analyzer.test\n            presidio_anonymizer_api_base: http://legacy-anonymizer.test\n";
const ARGS_TURN_LOGGING_OFF: &str = "callback_settings:\n  presidio:\n    logging_only: false\n    presidio_analyzer_api_base: http://analyzer.test\n    presidio_anonymizer_api_base: http://anonymizer.test\nlitellm_settings:\n  presidio_logging_only: true\n  callbacks: [presidio]\n";
const SETTING_LOGGING_ONLY: &str = "callback_settings:\n  presidio:\n    presidio_analyzer_api_base: http://analyzer.test\n    presidio_anonymizer_api_base: http://anonymizer.test\nlitellm_settings:\n  presidio_logging_only: true\n  callbacks: [presidio]\n";
const ARGS_LOGGING_ONLY: &str = "callback_settings:\n  presidio:\n    logging_only: true\n    presidio_analyzer_api_base: http://analyzer.test\n    presidio_anonymizer_api_base: http://anonymizer.test\nlitellm_settings:\n  presidio_logging_only: false\n  callbacks: [presidio]\n";
const LEGACY_LOGGING_ONLY: &str = "litellm_settings:\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        default_on: true\n        logging_only: true\n";

// callback_settings.presidio for litellm_settings.callbacks, then the default_on item's callback_args, each one roleless callback; a float threshold survives the args map
#[tokio::test]
async fn a_configured_and_a_legacy_presidio_each_build_one_callback() {
    let hooks = configured_hooks(&state_with(BOTH_PATHS)).await.unwrap();
    let [(first, configured), (second, legacy)] = hooks.as_slice() else {
        panic!("one hook per path");
    };
    assert_eq!([first, second], ["presidio"; 2]);
    assert!(!Arc::ptr_eq(configured, legacy));
    let classes = [configured.class_name(), legacy.class_name()];
    assert_eq!(classes, ["_OPTIONAL_PresidioPIIMasking"; 2]);
    let configured_guardrail = configured.guardrail().expect("the callback is a guardrail");
    let legacy_guardrail = legacy.guardrail().expect("the callback is a guardrail");
    let names = [
        configured_guardrail.guardrail_name(),
        legacy_guardrail.guardrail_name(),
    ];
    assert_eq!(names, [None, None]);
}

#[tokio::test]
async fn presidio_logging_only_is_replaced_by_args_with_logging_only_false() {
    let hooks = configured_hooks(&state_with(ARGS_TURN_LOGGING_OFF))
        .await
        .unwrap();
    let [(name, hook)] = hooks.as_slice() else {
        panic!("one configured position");
    };
    assert_eq!(name, "presidio");
    assert_eq!(hook.class_name(), "_OPTIONAL_PresidioPIIMasking");
}

// no proxy callback logging hook runs yet, so a logging_only callback stops startup instead of logging the PII
#[rstest]
#[case::from_the_setting(SETTING_LOGGING_ONLY)]
#[case::from_the_args(ARGS_LOGGING_ONLY)]
#[case::from_a_legacy_item(LEGACY_LOGGING_ONLY)]
#[tokio::test]
async fn a_logging_only_presidio_stops_startup(#[case] source: &str) {
    let built = configured_hooks(&state_with(source)).await;
    assert!(matches!(
        built,
        Err(HookError::Presidio(BuildError::LoggingOnly))
    ));
}

// _OPTIONAL_PresidioPIIMasking() raises when neither base is given nor set in the environment
#[tokio::test]
async fn a_presidio_without_bases_stops_startup() {
    let state = state_with("litellm_settings:\n  callbacks: [presidio]\n");
    let built = configured_hooks(&state).await;
    assert!(matches!(
        built,
        Err(HookError::Presidio(BuildError::Callback(_)))
    ));
}
