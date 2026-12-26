use rstest::rstest;

use crate::capability_classifier::validation::ValidationError;
use crate::complexity_config::error::ComplexityConfigError;
use crate::strategy_registration::error::RegistrationError;
use crate::strategy_registration::tests::{complexity, declared, register, registration};
use crate::tier_definitions::checks::ClassifierKind;
use crate::tier_definitions::error::TierDefinitionsError;
use crate::two_solver_classifier::error::TwoSolverError;

const LLM: &str = "        classifier_type: llm\n        classifier_llm_config: {model: judge}\n";
const OVERRIDE: &str = "        classifier_type: llm\n        classifier_llm_config: {model: judge, system_prompt: override}\n";
const CAPABILITY: &str = "        classifier_type: capability\n        classifier_llm_config: {model: judge}\n        capability_classifier_config: {efficient_tier: SIMPLE, capable_tier: COMPLEX, base_threshold: 0.5}\n";

fn rejected(config: &str, prompt: Option<&str>, examples: Option<&str>) -> RegistrationError {
    let (mut deployment, facts) = complexity(config);
    let fields = declared(&mut deployment);
    fields.classification_prompt = prompt.map(str::to_owned);
    fields.classification_examples = examples.map(str::to_owned);
    let registry = registration(true);
    let error = register(&registry, &deployment, &facts).unwrap_err();
    assert!(registry.published.load().complexity.entries.is_empty());
    error
}

#[rstest]
#[case::prompt(Some(" \t "), None, "classification_prompt")]
#[case::examples(None, Some("\n "), "classification_examples")]
fn blank_section(#[case] prompt: Option<&str>, #[case] examples: Option<&str>, #[case] name: &str) {
    let error = rejected(LLM, prompt, examples);
    let RegistrationError::ComplexityConfig(ComplexityConfigError::BlankText { field }) = error
    else {
        panic!("expected blank text");
    };
    assert_eq!(field, name);
}

#[rstest]
#[case::prompt("classification_prompt", 2000)]
#[case::examples("classification_examples", 4000)]
fn overlong_section(#[case] name: &str, #[case] limit: usize) {
    let text = "x".repeat(limit.saturating_add(1));
    let error = match name {
        "classification_prompt" => rejected(LLM, Some(&text), None),
        "classification_examples" => rejected(LLM, None, Some(&text)),
        _ => panic!("unknown classifier section"),
    };
    let RegistrationError::ComplexityConfig(ComplexityConfigError::TextTooLong { field, max }) =
        error
    else {
        panic!("expected overlong text");
    };
    assert_eq!((field, max), (name, limit));
}

#[rstest]
#[case::prompt(Some("rules"), None, "classification_prompt")]
#[case::examples(None, Some("cases"), "classification_examples")]
#[case::both(Some("rules"), Some("cases"), "classification_prompt")]
fn opening_conflicts(
    #[case] prompt: Option<&str>,
    #[case] examples: Option<&str>,
    #[case] name: &str,
) {
    let error = rejected(OVERRIDE, prompt, examples);
    let RegistrationError::ComplexityConfig(ComplexityConfigError::Tiers(
        TierDefinitionsError::OpeningWithSystemPrompt { field },
    )) = error
    else {
        panic!("expected system prompt conflict");
    };
    assert_eq!(field, name);
    let local = rejected("        classifier_type: heuristic\n", prompt, examples);
    let RegistrationError::ComplexityConfig(ComplexityConfigError::Tiers(
        TierDefinitionsError::OpeningRequiresClassifier {
            field: local_field,
            classifier,
        },
    )) = local
    else {
        panic!("expected LLM requirement");
    };
    assert_eq!((local_field, classifier), (name, ClassifierKind::Heuristic));
}

#[rstest]
#[case::prompt(Some("rules"), None)]
#[case::examples(None, Some("cases"))]
fn capability_owns_its_prompt(#[case] prompt: Option<&str>, #[case] examples: Option<&str>) {
    let error = rejected(CAPABILITY, prompt, examples);
    assert!(matches!(
        error,
        RegistrationError::CapabilityConfig(ValidationError::ClassificationPrompt)
    ));
}

#[rstest]
#[case::prompt(Some("rules"), None, "")]
#[case::examples(None, Some("cases"), "")]
#[case::system(None, None, ", system_prompt: override")]
#[case::rubric(None, None, ", classification_rubric: chat")]
fn llm_v2_owns_its_prompt(
    #[case] prompt: Option<&str>,
    #[case] examples: Option<&str>,
    #[case] extra: &str,
) {
    let config = format!(
        "        classifier_type: llm_v2\n        classifier_llm_config: {{model: judge{extra}}}\n        llm_v2_config: {{max_quality_gap: 0.25}}\n        tiers: {{SIMPLE: small, REASONING: large}}\n"
    );
    let error = rejected(&config, prompt, examples);
    assert!(matches!(
        error,
        RegistrationError::TwoSolver(TwoSolverError::PromptOverride)
    ));
}
