#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sections::llm_classifier::{
    ClassifierFallback, ClassifierType, Config, DEFAULT_BREAKER_ENABLED,
    DEFAULT_CLASSIFIER_FALLBACK, DEFAULT_CLASSIFIER_TYPE, DEFAULT_COOLDOWN_SECONDS,
    DEFAULT_TIMEOUT_MS, DEFAULT_VISION_ENABLED, DEFAULT_VISION_MAX_IMAGES, LlmConfig,
    ReasoningEffort, Rubric, Settings, VisionConfig,
};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.llm_classifier)
        .map_err(|error| error.to_string())
}

fn router(fields: &str) -> String {
    format!(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n{fields}"
    )
}

fn configured(fields: &str, variables: &[(&str, &str)]) -> Result<Config, String> {
    let resolved = settings(&router(fields), variables)?;
    Ok(resolved.deployments[0].clone().unwrap_or_default())
}

fn llm_fields(extra: &str) -> String {
    format!(
        "        classifier_type: llm\n        classifier_llm_config:\n          model: judge-model\n{extra}"
    )
}

#[test]
fn the_defaults_are_the_pinned_litellm_values() {
    assert_eq!(
        Config::default(),
        Config {
            classifier_type: DEFAULT_CLASSIFIER_TYPE,
            classifier_llm_config: None,
            classifier_fallback: DEFAULT_CLASSIFIER_FALLBACK,
        }
    );
    assert_eq!(DEFAULT_CLASSIFIER_TYPE, ClassifierType::Heuristic);
    assert_eq!(DEFAULT_CLASSIFIER_FALLBACK, ClassifierFallback::Heuristic);
    assert_eq!(DEFAULT_TIMEOUT_MS, 3000);
    const { assert!(DEFAULT_BREAKER_ENABLED) };
    assert!((DEFAULT_COOLDOWN_SECONDS - 30.0_f64).abs() < f64::EPSILON);
    const { assert!(!DEFAULT_VISION_ENABLED) };
    assert_eq!(DEFAULT_VISION_MAX_IMAGES, 1);
    assert_eq!(
        VisionConfig::default(),
        VisionConfig {
            enabled: false,
            max_images: 1,
        }
    );
}

#[test]
fn a_deployment_without_the_key_keeps_its_index() {
    let source =
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n";
    assert_eq!(
        settings(source, &[]).unwrap(),
        Settings {
            deployments: vec![None],
        }
    );
}

#[test]
fn an_empty_router_config_resolves_to_the_defaults() {
    let resolved = settings(&router("        {}\n"), &[]).unwrap();
    assert_eq!(resolved.deployments, vec![Some(Config::default())]);
}

#[test]
fn a_heuristic_router_may_leave_the_llm_config_unset() {
    let found = configured("        classifier_type: heuristic\n", &[]).unwrap();
    assert_eq!(found.classifier_type, ClassifierType::Heuristic);
    assert_eq!(found.classifier_llm_config, None);
}

#[test]
fn an_llm_config_fills_every_default_it_does_not_declare() {
    let found = configured(&llm_fields(""), &[]).unwrap();
    assert_eq!(found.classifier_type, ClassifierType::Llm);
    assert_eq!(
        found.classifier_llm_config,
        Some(LlmConfig {
            model: "judge-model".to_owned(),
            vision: VisionConfig::default(),
            reasoning_effort: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            circuit_breaker_enabled: DEFAULT_BREAKER_ENABLED,
            cooldown_seconds: DEFAULT_COOLDOWN_SECONDS,
            classification_rubric: None,
            system_prompt: None,
        })
    );
}

#[test]
fn declared_llm_values_replace_the_defaults() {
    let extra = concat!(
        "          vision:\n            enabled: true\n            max_images: 2\n",
        "          reasoning_effort: high\n",
        "          timeout_ms: 850\n",
        "          circuit_breaker_enabled: false\n",
        "          circuit_breaker_cooldown_seconds: 12.5\n",
        "          classification_rubric: agentic\n"
    );
    let found = configured(&llm_fields(extra), &[]).unwrap();
    let llm = found.classifier_llm_config.unwrap();
    assert_eq!(
        llm.vision,
        VisionConfig {
            enabled: true,
            max_images: 2,
        }
    );
    assert_eq!(llm.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(llm.timeout_ms, 850);
    assert!(!llm.circuit_breaker_enabled);
    assert!((llm.cooldown_seconds - 12.5_f64).abs() < f64::EPSILON);
    assert_eq!(llm.classification_rubric, Some(Rubric::Agentic));
}

#[test]
fn the_classifier_fallback_defaults_to_the_heuristic_scorer() {
    let found = configured("        classifier_fallback: default_model\n", &[]).unwrap();
    assert_eq!(found.classifier_fallback, ClassifierFallback::DefaultModel);
}

#[test]
fn environment_values_resolve_once_in_the_config() {
    let extra = concat!(
        "          timeout_ms: os.environ/TIMEOUT\n",
        "          vision:\n            enabled: os.environ/VISION\n",
        "            max_images: os.environ/IMAGES\n",
        "          circuit_breaker_enabled: os.environ/BREAKER\n",
        "          circuit_breaker_cooldown_seconds: os.environ/COOLDOWN\n",
        "          reasoning_effort: os.environ/EFFORT\n",
        "          classification_rubric: os.environ/RUBRIC\n"
    );
    let fields = llm_fields(extra);
    let found = configured(
        &fields,
        &[
            ("TIMEOUT", "400"),
            ("VISION", "true"),
            ("IMAGES", "3"),
            ("BREAKER", "false"),
            ("COOLDOWN", "8.5"),
            ("EFFORT", "medium"),
            ("RUBRIC", "business"),
        ],
    )
    .unwrap();
    let llm = found.classifier_llm_config.unwrap();
    assert_eq!(llm.timeout_ms, 400);
    assert!(llm.vision.enabled);
    assert_eq!(llm.vision.max_images, 3);
    assert!(!llm.circuit_breaker_enabled);
    assert!((llm.cooldown_seconds - 8.5_f64).abs() < f64::EPSILON);
    assert_eq!(llm.reasoning_effort, Some(ReasoningEffort::Medium));
    assert_eq!(llm.classification_rubric, Some(Rubric::Business));
}

#[test]
fn empty_environment_values_count_as_unset() {
    let extra = concat!(
        "          timeout_ms: os.environ/TIMEOUT\n",
        "          vision:\n            enabled: os.environ/VISION\n",
        "          reasoning_effort: os.environ/EFFORT\n",
        "          classification_rubric: os.environ/RUBRIC\n"
    );
    let fields = llm_fields(extra);
    let found = configured(
        &fields,
        &[
            ("TIMEOUT", ""),
            ("VISION", ""),
            ("EFFORT", ""),
            ("RUBRIC", ""),
        ],
    )
    .unwrap();
    let llm = found.classifier_llm_config.unwrap();
    assert_eq!(llm.timeout_ms, DEFAULT_TIMEOUT_MS);
    assert!(!llm.vision.enabled);
    assert_eq!(llm.reasoning_effort, None);
    assert_eq!(llm.classification_rubric, None);
}

#[test]
fn a_system_prompt_replaces_the_default_rubric() {
    let extra = "          system_prompt: |\n            Classify by data sensitivity.\n";
    let found = configured(&llm_fields(extra), &[]).unwrap();
    assert_eq!(
        found.classifier_llm_config.unwrap().system_prompt,
        Some("Classify by data sensitivity.\n".to_owned())
    );
}

#[rstest]
#[case("        classifier_type: llm\n", "classifier_llm_config")]
#[case("        classifier_type: heuristic_first\n", "classifier_llm_config")]
#[case("        classifier_type: hybrid\n", "classifier_llm_config")]
#[case("        classifier_type: capability\n", "classifier_llm_config")]
#[case("        classifier_type: llm_v2\n", "classifier_llm_config")]
fn a_kind_that_calls_the_classifier_requires_its_config(#[case] fields: &str, #[case] path: &str) {
    let error = configured(fields, &[]).unwrap_err();
    assert!(error.contains(path), "{error}");
}

#[test]
fn an_llm_config_without_a_model_is_rejected() {
    let error = configured(
        "        classifier_type: llm\n        classifier_llm_config:\n          timeout_ms: 400\n",
        &[],
    )
    .unwrap_err();
    assert!(error.contains("classifier_llm_config.model"), "{error}");
}

#[test]
fn a_blank_system_prompt_is_rejected() {
    let extra = "          system_prompt: \"   \"\n";
    let error = configured(&llm_fields(extra), &[]).unwrap_err();
    assert!(error.contains("system_prompt"), "{error}");
}

#[test]
fn a_rubric_beside_a_system_prompt_is_rejected() {
    let extra = "          classification_rubric: chat\n          system_prompt: custom\n";
    let error = configured(&llm_fields(extra), &[]).unwrap_err();
    assert!(error.contains("system_prompt"), "{error}");
}

#[rstest]
#[case("          circuit_breaker_cooldown_seconds: 0\n")]
#[case("          circuit_breaker_cooldown_seconds: -1.5\n")]
#[case("          vision:\n            max_images: 0\n")]
#[case("          vision:\n            max_images: -1\n")]
fn a_bound_the_declaration_refuses_is_rejected(#[case] extra: &str) {
    let error = configured(&llm_fields(extra), &[]).unwrap_err();
    assert!(error.contains("classifier_llm_config"), "{error}");
}

#[test]
fn a_negative_timeout_loads_as_an_immediate_timeout() {
    let found = configured(&llm_fields("          timeout_ms: -1\n"), &[]).unwrap();
    assert_eq!(found.classifier_llm_config.unwrap().timeout_ms, -1);
}

#[rstest]
#[case("        classifier_type: unknown\n", "classifier_type")]
#[case("        classifier_fallback: cheapest\n", "classifier_fallback")]
fn a_value_outside_the_declared_literals_is_rejected(#[case] fields: &str, #[case] path: &str) {
    let error = configured(fields, &[]).unwrap_err();
    assert!(error.contains(path), "{error}");
}

#[rstest]
#[case("          reasoning_effort: extreme\n", "reasoning_effort")]
#[case("          classification_rubric: fancy\n", "classification_rubric")]
fn an_unknown_llm_enum_value_is_rejected(#[case] extra: &str, #[case] path: &str) {
    let error = configured(&llm_fields(extra), &[]).unwrap_err();
    assert!(error.contains(path), "{error}");
}

#[test]
fn a_quoted_boolean_is_rejected_as_the_wrong_type() {
    let extra = "          circuit_breaker_enabled: \"true\"\n";
    let error = configured(&llm_fields(extra), &[]).unwrap_err();
    assert!(error.contains("circuit_breaker_enabled"), "{error}");
}

#[test]
fn a_whole_float_where_the_declaration_asks_for_an_int_is_rejected() {
    let extra = "          timeout_ms: 1.5\n";
    let error = configured(&llm_fields(extra), &[]).unwrap_err();
    assert!(error.contains("timeout_ms"), "{error}");
}

#[rstest]
#[case("heuristic_v2", ClassifierType::HeuristicV2, "")]
#[case("llm", ClassifierType::Llm, "")]
#[case("capability", ClassifierType::Capability, "")]
#[case("llm_v2", ClassifierType::LlmV2, "")]
#[case("custom", ClassifierType::Custom, "")]
#[case("heuristic_first", ClassifierType::HeuristicFirst, "")]
#[case("hybrid", ClassifierType::Hybrid, "")]
#[case(
    "jev",
    ClassifierType::Jev,
    "        jev_classifier_config:\n          {}\n"
)]
fn every_classifier_type_literal_parses(
    #[case] text: &str,
    #[case] expected: ClassifierType,
    #[case] sibling: &str,
) {
    let found = configured(&format!("        classifier_type: {text}\n{sibling}"), &[]);
    if expected.uses_llm() {
        let error = found.unwrap_err();
        assert!(error.contains("classifier_llm_config"), "{error}");
    } else {
        assert_eq!(found.unwrap().classifier_type, expected);
    }
}

#[rstest]
#[case("none", ReasoningEffort::NoReasoning)]
#[case("minimal", ReasoningEffort::Minimal)]
#[case("low", ReasoningEffort::Low)]
#[case("medium", ReasoningEffort::Medium)]
#[case("high", ReasoningEffort::High)]
#[case("xhigh", ReasoningEffort::XHigh)]
#[case("max", ReasoningEffort::Max)]
fn every_reasoning_effort_literal_parses(#[case] text: &str, #[case] expected: ReasoningEffort) {
    let extra = format!("          reasoning_effort: {text}\n");
    let found = configured(&llm_fields(&extra), &[]).unwrap();
    assert_eq!(
        found.classifier_llm_config.unwrap().reasoning_effort,
        Some(expected)
    );
    assert_eq!(expected.name(), text);
}

#[rstest]
#[case("legacy", Rubric::Legacy)]
#[case("agentic", Rubric::Agentic)]
#[case("chat", Rubric::Chat)]
#[case("business", Rubric::Business)]
fn every_rubric_literal_parses(#[case] text: &str, #[case] expected: Rubric) {
    let extra = format!("          classification_rubric: {text}\n");
    let llm = configured(&llm_fields(&extra), &[])
        .unwrap()
        .classifier_llm_config;
    assert_eq!(
        llm.and_then(|config| config.classification_rubric),
        Some(expected)
    );
}
