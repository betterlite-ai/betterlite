#![cfg(test)]

use betterlite_config::sections::llm_classifier as section;

use crate::classifier_context::images::ClassifierGate;
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::prompt::{built_in_tier_prompt, custom_tier_prompt};
use crate::classifier_verdict::rubric::ClassificationRubric;

use super::{Fixture, build_tiers, fixture};

#[test]
fn llm_classifier_settings() {
    let (settings, _llm_scorer) = fixture(&Fixture::new(section::ClassifierType::Llm));
    let tiers = build_tiers(None);
    let window = u64::try_from(ContextSettings::default().window_size).unwrap_or(u64::MAX);
    let expected = built_in_tier_prompt(None, window, &tiers.labeled_tiers(), None, None)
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
    let disabled = Fixture::new(section::ClassifierType::Llm).with_breaker(false);
    let (open, _breaker_scorer) = fixture(&disabled);
    assert_eq!(open.circuit_cooldown_seconds, None);

    let operator = "Classify by data sensitivity.";
    let configured = Fixture::new(section::ClassifierType::Llm).with_system_prompt(operator);
    let (with_operator, _operator_scorer) = fixture(&configured);
    assert_eq!(
        with_operator
            .llm
            .as_ref()
            .map(|llm| llm.system_prompt.as_str()),
        Some(operator)
    );

    let rubric = Fixture::new(section::ClassifierType::Llm).with_rubric(section::Rubric::Agentic);
    let (with_rubric, _rubric_scorer) = fixture(&rubric);
    let expected_agentic = built_in_tier_prompt(
        None,
        window,
        &tiers.labeled_tiers(),
        Some(ClassificationRubric::Agentic),
        None,
    )
    .expect("the agentic classifier prompt builds");
    assert_eq!(
        with_rubric
            .llm
            .as_ref()
            .map(|llm| llm.system_prompt.as_str()),
        Some(expected_agentic.as_str())
    );

    let custom = Fixture::new(section::ClassifierType::Llm).with_fallback_tier("PREMIUM");
    let (with_custom, _custom_scorer) = fixture(&custom);
    let definitions = build_tiers(Some("PREMIUM"));
    let expected_custom = custom_tier_prompt(
        definitions.definitions.as_deref().unwrap_or_default(),
        None,
        window,
        None,
    )
    .expect("the custom classifier prompt builds");
    assert_eq!(
        with_custom
            .llm
            .as_ref()
            .map(|llm| llm.system_prompt.as_str()),
        Some(expected_custom.as_str())
    );

    let effort = Fixture::new(section::ClassifierType::Llm)
        .with_reasoning_effort(section::ReasoningEffort::High);
    let (with_effort, _effort_scorer) = fixture(&effort);
    assert_eq!(
        with_effort
            .llm
            .as_ref()
            .and_then(|llm| llm.reasoning_effort.as_deref()),
        Some("high")
    );
}
