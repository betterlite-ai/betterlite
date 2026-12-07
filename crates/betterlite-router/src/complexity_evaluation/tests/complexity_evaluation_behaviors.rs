use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;

use crate::complexity_evaluation::dataset::{classify, pinned_corpus};
use crate::complexity_evaluation::outcome::RunOutcome;
use crate::complexity_evaluation::presets::{attribution, bundled_presets};
use crate::complexity_evaluation::tests::pinned;
use crate::complexity_scoring::tier::ComplexityTier;
use crate::fuse_presets::get_fuse_presets;

type CaseRow = (usize, &'static str, &'static str, &'static str, bool, bool);

#[test]
fn the_pinned_corpus_keeps_every_case_from_the_source_eval_suite() {
    let corpus = pinned_corpus().unwrap();
    assert_eq!(corpus.cases.len(), 29);
    let first = &corpus.cases[0];
    assert_eq!(first.prompt, "Hello!");
    assert_eq!(first.expected_tier, ComplexityTier::Simple);
    assert_eq!(first.description, "Basic greeting");
    assert_eq!(first.system_prompt, None);
    assert_eq!(first.acceptable_tiers, None);
    assert!(corpus.cases.iter().all(|case| case.system_prompt.is_none()));
    let with_acceptable: Vec<usize> = corpus
        .cases
        .iter()
        .zip(1_usize..)
        .filter(|(case, _number)| case.acceptable_tiers.is_some())
        .map(|(_case, number)| number)
        .collect();
    assert_eq!(
        with_acceptable,
        [11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 24, 27, 28, 29]
    );
}

#[test]
fn the_corpus_and_the_preset_catalog_record_their_source_attribution_and_version() {
    let corpus = pinned_corpus().unwrap().attribution;
    assert_eq!(
        corpus.source,
        "litellm/router_strategy/complexity_router/evals/eval_complexity_router.py"
    );
    assert_eq!(corpus.version, "1.105.1");
    assert_eq!(corpus.commit, "d665dc1a6315847fcad6cc2c1264ceb47c06abce");
    let presets = attribution();
    assert_eq!(
        presets.source,
        "litellm/proxy/public_endpoints/autorouter_presets.json"
    );
    assert_eq!(presets.version, "1.105.1");
    assert_eq!(presets.commit, "d665dc1a6315847fcad6cc2c1264ceb47c06abce");
}

#[rstest]
#[case::case_01((0, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_02((1, "SIMPLE", "SIMPLE", "-0.000000", true, false))]
#[case::case_03((2, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_04((3, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_05((4, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_06((5, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_07((6, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_08((7, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_09((8, "SIMPLE", "SIMPLE", "-0.100000", true, false))]
#[case::case_10((9, "SIMPLE", "SIMPLE", "-0.100000", true, false))]
#[case::case_11((10, "MEDIUM", "SIMPLE", "-0.100000", false, true))]
#[case::case_12((11, "MEDIUM", "SIMPLE", "-0.150000", false, true))]
#[case::case_13((12, "MEDIUM", "MEDIUM", "0.150000", true, true))]
#[case::case_14((13, "MEDIUM", "MEDIUM", "0.200000", true, true))]
#[case::case_15((14, "MEDIUM", "MEDIUM", "0.300000", true, true))]
#[case::case_16((15, "COMPLEX", "COMPLEX", "0.400000", true, true))]
#[case::case_17((16, "COMPLEX", "MEDIUM", "0.300000", false, true))]
#[case::case_18((17, "COMPLEX", "SIMPLE", "0.125000", false, false))]
#[case::case_19((18, "COMPLEX", "MEDIUM", "0.300000", false, true))]
#[case::case_20((19, "COMPLEX", "MEDIUM", "0.300000", false, true))]
#[case::case_21((20, "REASONING", "REASONING", "0.200000", true, false))]
#[case::case_22((21, "REASONING", "REASONING", "0.400000", true, false))]
#[case::case_23((22, "REASONING", "REASONING", "0.550000", true, false))]
#[case::case_24((23, "REASONING", "REASONING", "0.250000", true, true))]
#[case::case_25((24, "REASONING", "REASONING", "0.250000", true, false))]
#[case::case_26((25, "SIMPLE", "SIMPLE", "-0.150000", true, false))]
#[case::case_27((26, "SIMPLE", "SIMPLE", "-0.100000", true, true))]
#[case::case_28((27, "SIMPLE", "SIMPLE", "-0.100000", true, true))]
#[case::case_29((28, "SIMPLE", "SIMPLE", "-0.100000", true, true))]
fn the_pinned_corpus_classifies_each_prompt_at_its_reference_tier(#[case] row: CaseRow) {
    let (index, expected, actual, score, exact, acceptable_pass) = row;
    let evaluation = pinned();
    let outcome = &evaluation.cases[index];
    assert_eq!(outcome.case, index.checked_add(1).unwrap());
    assert_eq!(outcome.expected.name(), expected);
    assert_eq!(outcome.actual.name(), actual);
    let points = outcome.score;
    assert_eq!(format!("{points:.6}"), score);
    assert_eq!(outcome.exact, exact);
    assert_eq!(outcome.acceptable_pass, acceptable_pass);
}

#[test]
fn the_pinned_report_passes_28_of_the_29_cases() {
    let evaluation = pinned();
    assert_eq!(evaluation.passed, 28);
    assert_eq!(evaluation.total, 29);
    let outcome = RunOutcome::for_report(evaluation.passed, evaluation.total).unwrap();
    assert_eq!(outcome, RunOutcome::Passed);
    assert_eq!(outcome.exit_code(), 0);
}

#[test]
fn the_failing_case_is_reported_with_its_truncated_prompt_and_three_decimal_score() {
    let evaluation = pinned();
    assert_eq!(evaluation.failures.len(), 1);
    let failure = &evaluation.failures[0];
    assert_eq!(failure.case, 18);
    assert_eq!(failure.description, "Deep technical explanation");
    assert_eq!(
        failure.prompt,
        "Explain the differences between TCP and UDP protocols, including use cases for e..."
    );
    assert_eq!(failure.prompt.chars().count(), 83);
    assert_eq!(failure.expected, ComplexityTier::Complex);
    assert_eq!(failure.actual.name(), "SIMPLE");
    let points = failure.score;
    assert_eq!(format!("{points:.3}"), "0.125");
    assert_eq!(
        failure.signals.as_slice(),
        ["technical (distributed, performance, tcp)"]
    );
    assert_eq!(
        failure.acceptable,
        Some(vec![ComplexityTier::Medium, ComplexityTier::Complex])
    );
}

#[test]
fn exact_matches_are_counted_separately_from_acceptable_tier_passes() {
    let accuracy = pinned().accuracy();
    assert_eq!(accuracy.exact_matches, 23);
    assert_eq!(accuracy.passed, 28);
    assert_eq!(accuracy.total, 29);
    assert_eq!(accuracy.acceptable_only, [11, 12, 17, 19, 20]);
}

#[rstest]
#[case::pinned_corpus(28, 29, RunOutcome::Passed)]
#[case::clear_failure(10, 29, RunOutcome::Failed)]
#[case::between_the_thresholds(25, 29, RunOutcome::Warning)]
fn the_report_outcome_follows_the_pinned_thresholds(
    #[case] passed: usize,
    #[case] total: usize,
    #[case] expected: RunOutcome,
) {
    assert_eq!(RunOutcome::for_report(passed, total).unwrap(), expected);
}

#[rstest]
#[case::short_greeting(
    "Hello!",
    "You are a coding agent. Write code to implement a function, debug the error, and optimize the algorithm step by step."
)]
#[case::medium_prompt(
    "Summarize the history of the Roman Republic",
    "You must think through every request, explain your reasoning step by step, analyze this carefully, and compare the pros and cons."
)]
fn a_system_prompt_never_changes_the_classification(
    #[case] prompt: &str,
    #[case] system_prompt: &str,
) {
    let without = classify(prompt, None).unwrap();
    let with = classify(prompt, Some(system_prompt)).unwrap();
    assert_eq!(without.tier, with.tier);
    let left = without.score;
    let right = with.score;
    assert_eq!(format!("{left:.6}"), format!("{right:.6}"));
    assert_eq!(without.signals, with.signals);
}

#[test]
fn the_greeting_is_classified_simple_as_the_source_expects() {
    let outcome = classify("Hello!", None).unwrap();
    assert_eq!(outcome.tier.name(), "SIMPLE");
    let points = outcome.score;
    assert_eq!(format!("{points:.6}"), "-0.150000");
    assert_eq!(
        outcome.signals.as_slice(),
        ["short (1 tokens)", "simple (hello)"]
    );
}

#[test]
fn every_bundled_preset_is_read_as_typed_data() {
    let presets = bundled_presets().unwrap();
    let names: Vec<&str> = presets.keys().map(String::as_str).collect();
    assert_eq!(
        names.as_slice(),
        [
            "1m_context",
            "anthropic_family",
            "gemini_family",
            "lite",
            "openai_family"
        ]
    );
    let lite = &presets["lite"];
    assert_eq!(lite.label, "Lite");
    assert_eq!(
        lite.complexity_router_config.tiers.simple,
        ["deepseek-v4-flash"]
    );
    assert_eq!(
        lite.complexity_router_config.tiers.medium,
        ["muse-spark-1.3"]
    );
    assert_eq!(lite.complexity_router_config.tiers.complex, ["kimi-k3"]);
    assert_eq!(
        lite.complexity_router_config.tiers.reasoning,
        ["claude-opus-5-5"]
    );
    assert_eq!(
        lite.complexity_router_config.extra["classifier_type"],
        Json::Text("llm".to_owned())
    );
    assert_eq!(
        lite.complexity_router_config.extra["classifier_context_window_size"],
        Json::Number(Number::from(0_u8))
    );
    assert!(lite.extra.is_empty());
}

#[test]
fn a_family_preset_keeps_its_passthrough_configuration() {
    let presets = bundled_presets().unwrap();
    let family = &presets["1m_context"];
    assert_eq!(
        family.complexity_router_config.extra["classifier_type"],
        Json::Text("heuristic_v2".to_owned())
    );
    assert!(
        family
            .complexity_router_config
            .extra
            .contains_key("tier_model_configs")
    );
}

#[test]
fn a_preset_config_serializes_its_tiers_before_the_passthrough_keys() {
    let presets = bundled_presets().unwrap();
    let config = &presets["1m_context"].complexity_router_config;
    let Json::Object(fields) = config.to_json() else {
        panic!("a preset config is a JSON object");
    };
    let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    assert_eq!(
        keys.as_slice(),
        [
            "tiers",
            "tier_model_configs",
            "classifier_type",
            "escalation_keywords",
            "classification_mode",
            "session_affinity",
            "modality_routing",
            "modality_pin_override",
            "deployment_affinity"
        ]
    );
    assert_eq!(fields["tiers"], config.tiers.to_json());
}

#[test]
fn an_unknown_preset_id_resolves_to_no_record() {
    let presets = bundled_presets().unwrap();
    assert!(presets.get("LITE").is_none());
    assert!(presets.get("does-not-exist").is_none());
    assert!(presets.get("").is_none());
}

#[test]
fn the_fuse_catalog_is_the_pinned_production_catalog() {
    let catalog = get_fuse_presets().unwrap();
    assert_eq!(catalog.version, "2026-09-22-v1");
    assert_eq!(catalog.models.len(), 12);
    assert_eq!(catalog.harnesses.len(), 5);
    assert_eq!(catalog.models[0].id, "gpt-6-astra-v1");
    assert_eq!(catalog.harnesses[1].id, "claude-code-v1");
}
