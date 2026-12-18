#![cfg(test)]

use betterlite_config::sections::llm_classifier as section;
use betterlite_models::decisions::Json;

use crate::classifier_context::images::ClassifierGate;
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::prompt::{built_in_tier_prompt, custom_tier_prompt};
use crate::classifier_verdict::rubric::ClassificationRubric;

use super::{Fixture, Reply, build_tiers, fixture, harness, object, request};

#[test]
fn llm_classifier_settings() {
    the_gate_and_defaults();
    the_operator_prompt();
    the_agentic_rubric();
    the_custom_tier_prompt();
    the_reasoning_effort();
}

fn the_gate_and_defaults() {
    let (settings, _llm_scorer) = fixture(&Fixture::new(section::ClassifierType::Llm));
    let expected = built_in_tier_prompt(
        None,
        window(),
        &build_tiers(None).labeled_tiers(),
        None,
        None,
    )
    .expect("the built-in classifier prompt builds");
    let llm = settings.llm.as_ref().expect("the llm settings resolve");
    assert_eq!(llm.system_prompt, expected);
    assert_eq!(settings.gate, ClassifierGate::CallsLlm);
    assert_eq!(
        settings.circuit_cooldown_seconds,
        Some(section::DEFAULT_COOLDOWN_SECONDS)
    );
    let (heuristic, _heuristic_scorer) = fixture(&Fixture::new(section::ClassifierType::Heuristic));
    assert_eq!(heuristic.gate, ClassifierGate::DoesNotCallLlm);
    assert_eq!(heuristic.circuit_cooldown_seconds, None);
    let (open, _breaker_scorer) =
        fixture(&Fixture::new(section::ClassifierType::Llm).with_breaker(false));
    assert_eq!(open.circuit_cooldown_seconds, None);
}

fn the_operator_prompt() {
    let operator = "Classify by data sensitivity.";
    let configured = Fixture::new(section::ClassifierType::Llm).with_system_prompt(operator);
    assert_system_prompt(&configured, operator);
}

fn the_agentic_rubric() {
    let rubric = Fixture::new(section::ClassifierType::Llm).with_rubric(section::Rubric::Agentic);
    let expected = built_in_tier_prompt(
        None,
        window(),
        &build_tiers(None).labeled_tiers(),
        Some(ClassificationRubric::Agentic),
        None,
    )
    .expect("the agentic classifier prompt builds");
    assert_system_prompt(&rubric, expected.as_str());
}

fn the_custom_tier_prompt() {
    let custom = Fixture::new(section::ClassifierType::Llm).with_fallback_tier("PREMIUM");
    let definitions = build_tiers(Some("PREMIUM"));
    let expected = custom_tier_prompt(
        definitions.definitions.as_deref().unwrap_or_default(),
        None,
        window(),
        None,
    )
    .expect("the custom classifier prompt builds");
    assert_system_prompt(&custom, expected.as_str());
}

fn the_reasoning_effort() {
    let effort = Fixture::new(section::ClassifierType::Llm)
        .with_reasoning_effort(section::ReasoningEffort::High);
    let (settings, _effort_scorer) = fixture(&effort);
    assert_eq!(
        settings
            .llm
            .as_ref()
            .and_then(|config| config.reasoning_effort.as_deref()),
        Some("high")
    );
}

fn window() -> u64 {
    u64::try_from(ContextSettings::default().window_size).unwrap_or(u64::MAX)
}

fn assert_system_prompt(spec: &Fixture, expected: &str) {
    let (settings, _scorer) = fixture(spec);
    assert_eq!(
        settings
            .llm
            .as_ref()
            .map(|config| config.system_prompt.as_str()),
        Some(expected)
    );
}

#[tokio::test(start_paused = true)]
async fn tier_call_has_no_token_limit() {
    let (service, completion, _clock) = harness(
        &Fixture::new(section::ClassifierType::Llm),
        vec![Reply::Failed],
    );
    let _result = service.classify(&request("api", &[], None)).await.unwrap();
    let call = completion.last_call();
    let proxy = object(&call.proxy_server_request);
    let body = object(proxy.get("body").unwrap());
    assert!(!body.contains_key("max_tokens"));
    assert!(!body.contains_key("max_output_tokens"));
    let format: Json =
        serde_json::from_value(serde_json::to_value(&call.response_format).unwrap()).unwrap();
    assert_eq!(body.get("response_format"), Some(&format));
}
