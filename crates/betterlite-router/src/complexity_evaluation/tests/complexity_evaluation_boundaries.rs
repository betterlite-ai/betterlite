use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::complexity_evaluation::dataset::{EvalCase, run};
use crate::complexity_evaluation::error::EvaluationError;
use crate::complexity_evaluation::outcome::RunOutcome;
use crate::complexity_evaluation::presets::{AutoRouterPreset, PresetTiers};
use crate::complexity_scoring::tier::ComplexityTier;

#[rstest]
#[case::no_passes_at_all(0, 1, RunOutcome::Failed)]
#[case::just_above_zero(1, 10, RunOutcome::Failed)]
#[case::below_the_failure_floor(7, 10, RunOutcome::Failed)]
#[case::exact_matches_alone(23, 29, RunOutcome::Failed)]
#[case::just_below_80_percent(79, 100, RunOutcome::Failed)]
#[case::exactly_80_percent(80, 100, RunOutcome::Warning)]
#[case::just_above_80_percent(81, 100, RunOutcome::Warning)]
#[case::eighty_percent_of_ten(8, 10, RunOutcome::Warning)]
#[case::just_below_90_percent(89, 100, RunOutcome::Warning)]
#[case::exactly_90_percent(90, 100, RunOutcome::Passed)]
#[case::ninety_percent_of_ten(9, 10, RunOutcome::Passed)]
#[case::just_above_90_percent(91, 100, RunOutcome::Passed)]
#[case::every_case_passed(29, 29, RunOutcome::Passed)]
#[case::more_passes_than_cases(30, 29, RunOutcome::Passed)]
fn a_report_outcome_takes_the_boundary_it_reaches(
    #[case] passed: usize,
    #[case] total: usize,
    #[case] expected: RunOutcome,
) {
    assert_eq!(RunOutcome::for_report(passed, total).unwrap(), expected);
}

#[test]
fn the_exit_code_is_one_only_below_the_failure_floor() {
    assert_eq!(RunOutcome::Failed.exit_code(), 1);
    assert_eq!(RunOutcome::Warning.exit_code(), 0);
    assert_eq!(RunOutcome::Passed.exit_code(), 0);
}

#[test]
fn an_empty_corpus_has_no_pass_rate() {
    let empty = run(&[]).unwrap();
    assert_eq!(empty.total, 0);
    assert_eq!(empty.passed, 0);
    assert!(empty.cases.is_empty());
    assert!(empty.failures.is_empty());
    assert!(matches!(
        RunOutcome::for_report(empty.passed, empty.total),
        Err(EvaluationError::EmptyCorpus)
    ));
}

#[rstest]
#[case::passed_count_overflows(usize::MAX, 1)]
#[case::case_count_overflows(0, usize::MAX)]
fn a_count_too_large_to_scale_is_an_overflow_error(#[case] passed: usize, #[case] total: usize) {
    assert!(matches!(
        RunOutcome::for_report(passed, total),
        Err(EvaluationError::Overflow)
    ));
}

#[rstest]
#[case::eighty_characters(80, "a", false)]
#[case::eighty_one_characters(81, "a", true)]
#[case::eighty_one_multibyte_characters(81, "\u{e9}", true)]
fn a_failure_preview_cuts_the_prompt_at_eighty_characters(
    #[case] length: usize,
    #[case] unit: &str,
    #[case] truncated: bool,
) {
    let prompt = unit.repeat(length);
    let case = EvalCase {
        prompt: prompt.clone(),
        expected_tier: ComplexityTier::Reasoning,
        description: "preview".to_owned(),
        system_prompt: None,
        acceptable_tiers: None,
    };
    let evaluation = run(&[case]).unwrap();
    assert_eq!(evaluation.failures.len(), 1);
    let reported = &evaluation.failures[0].prompt;
    if truncated {
        let prefix: String = prompt.chars().take(80).collect();
        let expected = format!("{prefix}...");
        assert_eq!(reported.as_str(), expected.as_str());
        assert_eq!(reported.chars().count(), 83);
    } else {
        assert_eq!(reported.as_str(), prompt.as_str());
        assert_eq!(reported.chars().count(), 80);
    }
}

#[rstest]
#[case::acceptable_list_holds_the_actual(true)]
#[case::acceptable_list_misses_the_actual(false)]
fn an_acceptable_tier_list_passes_only_on_a_member(#[case] accepted: bool) {
    let acceptable = if accepted {
        vec![ComplexityTier::Simple]
    } else {
        vec![ComplexityTier::Medium]
    };
    let case = EvalCase {
        prompt: "Hello!".to_owned(),
        expected_tier: ComplexityTier::Complex,
        description: "acceptable".to_owned(),
        system_prompt: None,
        acceptable_tiers: Some(acceptable),
    };
    let evaluation = run(&[case]).unwrap();
    let outcome = &evaluation.cases[0];
    assert!(!outcome.exact);
    assert_eq!(outcome.acceptable_pass, accepted);
    assert_eq!(evaluation.passed, usize::from(accepted));
    assert_eq!(evaluation.failures.len(), usize::from(!accepted));
}

#[test]
fn an_empty_acceptable_tier_list_is_used_as_given() {
    let case = EvalCase {
        prompt: "Hello!".to_owned(),
        expected_tier: ComplexityTier::Reasoning,
        description: "empty".to_owned(),
        system_prompt: None,
        acceptable_tiers: Some(Vec::new()),
    };
    let evaluation = run(&[case]).unwrap();
    assert_eq!(evaluation.passed, 0);
    assert_eq!(evaluation.failures.len(), 1);
    assert_eq!(evaluation.failures[0].acceptable, Some(Vec::new()));
}

#[rstest]
#[case::unknown_tier(
    r#"{"prompt":"p","expected_tier":"NANO","description":"d"}"#,
    "unknown variant"
)]
#[case::unknown_field(
    r#"{"prompt":"p","expected_tier":"SIMPLE","description":"d","extra":1}"#,
    "unknown field"
)]
#[case::missing_description(
    r#"{"prompt":"p","expected_tier":"SIMPLE"}"#,
    "missing field `description`"
)]
fn the_corpus_rejects_cases_outside_the_declared_shape(#[case] raw: &str, #[case] reason: &str) {
    let error = serde_json::from_str::<EvalCase>(raw).unwrap_err();
    assert!(error.to_string().contains(reason));
}

#[rstest]
#[case::missing_reasoning(
    r#"{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"]}"#,
    "missing field `REASONING`"
)]
#[case::unknown_tier(
    r#"{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"],"NANO":[]}"#,
    "unknown field `NANO`"
)]
#[case::non_text_model(
    r#"{"SIMPLE":["a"],"MEDIUM":[1],"COMPLEX":["c"],"REASONING":["d"]}"#,
    "invalid type"
)]
fn the_preset_tiers_hold_exactly_the_four_built_in_tiers(#[case] raw: &str, #[case] reason: &str) {
    let error = serde_json::from_str::<PresetTiers>(raw).unwrap_err();
    assert!(error.to_string().contains(reason));
}

#[test]
fn a_key_betterlite_does_not_read_is_kept_verbatim() {
    let raw = r#"{"label":"L","description":"D","complexity_router_config":{"tiers":{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"]},"future_config":true},"future_record":{"nested":[1]}}"#;
    let preset: AutoRouterPreset = serde_json::from_str(raw).unwrap();
    assert_eq!(
        preset.complexity_router_config.extra["future_config"],
        Json::Bool(true)
    );
    assert_eq!(
        preset.extra["future_record"],
        serde_json::from_str::<Json>(r#"{"nested":[1]}"#).unwrap()
    );
}

#[test]
fn a_preset_without_tiers_is_rejected() {
    let error = serde_json::from_str::<AutoRouterPreset>(
        r#"{"label":"L","description":"D","complexity_router_config":{"classifier_type":"heuristic"}}"#,
    )
    .unwrap_err();
    assert!(error.to_string().contains("missing field `tiers`"));
}
