#![cfg(test)]

use std::slice;

use indexmap::IndexMap;
use rstest::rstest;

use super::builders::{
    BlockedAction, blocked_word_sets, build_all_names_per_competitor, build_guardrail_definitions,
};
use super::clean::clean_competitor_line;
use super::constants::{MAX_COMPETITOR_NAMES_VARIABLE, TEMPERATURE_VARIABLE};
use super::error::EnrichmentError;
use super::prompts::{build_refinement_prompt, build_variations_prompt, read_prompt};
use super::settings::{CompetitorSettings, CompetitorSettingsError};
use super::variations::parse_variations_response;
use crate::template_catalog::TemplateRecord;

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn map(entries: &[(&str, &[&str])]) -> IndexMap<String, Vec<String>> {
    entries
        .iter()
        .map(|(name, values)| ((*name).to_owned(), names(values)))
        .collect()
}

fn definition(name: &str) -> TemplateRecord {
    let text = format!(
        r#"{{"guardrail_name":"{name}","litellm_params":{{"guardrail":"litellm_content_filter"}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

#[test]
fn clean_strips_bullets_and_surrounding_whitespace() {
    assert_eq!(
        clean_competitor_line("  .-) Acme Airways .  "),
        Some(String::from("Acme Airways"))
    );
}

#[test]
fn clean_keeps_a_leading_number_and_its_dot() {
    assert_eq!(
        clean_competitor_line("1. Acme"),
        Some(String::from("1. Acme"))
    );
}

#[test]
fn clean_drops_a_line_of_one_character() {
    assert_eq!(clean_competitor_line(" A "), None);
    assert_eq!(clean_competitor_line("--) "), None);
}

#[test]
fn clean_counts_characters_and_not_bytes() {
    assert_eq!(clean_competitor_line("\u{e9}"), None);
    assert_eq!(
        clean_competitor_line("\u{e9}\u{e9}"),
        Some(String::from("\u{e9}\u{e9}"))
    );
}

#[test]
fn parse_matches_a_line_ignoring_case_and_removes_the_name_itself() {
    let parsed =
        parse_variations_response("acme: Akme, ACME, acme corp, , Akme", &names(&["Acme"]));
    assert_eq!(parsed["Acme"], names(&["Akme", "acme corp", "Akme"]));
}

#[test]
fn parse_skips_unknown_lines_and_keeps_the_first_position_on_replacement() {
    let parsed = parse_variations_response(
        "Globex: Gex\nUnknown: x\nAcme: Akme\nGLOBEX: Globex Inc\nAcme: Acmi",
        &names(&["Acme", "Globex"]),
    );
    let keys: Vec<&str> = parsed.keys().map(String::as_str).collect();
    assert_eq!(keys, ["Globex", "Acme"]);
    assert_eq!(parsed["Globex"], names(&["Globex Inc"]));
    assert_eq!(parsed["Acme"], names(&["Acmi"]));
}

#[test]
fn parse_collapses_competitors_that_differ_only_in_case() {
    let parsed = parse_variations_response("acme: Akme\nACME: Acmi", &names(&["Acme", "ACME"]));
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed["ACME"], names(&["Acmi"]));
}

#[test]
fn names_describe_the_competitor_and_its_variations() {
    let competitors = names(&["Acme"]);
    let variations = map(&[("Acme", &["Akme"])]);
    let all_names = build_all_names_per_competitor(&competitors, &variations);
    let words = blocked_word_sets(&competitors, &all_names, "Brand").names;
    assert_eq!(words.len(), 2);
    assert_eq!(words[0].keyword, "Acme");
    assert_eq!(words[0].description, "Competitor: Acme");
    assert_eq!(words[1].keyword, "Akme");
    assert_eq!(words[1].description, "Competitor variation (Acme): Akme");
    assert!(words.iter().all(|word| word.action == BlockedAction::Block));
}

#[test]
fn names_recommendation_prefixes_come_in_litellm_order() {
    let competitors = names(&["Acme"]);
    let all_names = build_all_names_per_competitor(&competitors, &IndexMap::new());
    let words = blocked_word_sets(&competitors, &all_names, "Brand").recommendations;
    let keywords: Vec<&str> = words.iter().map(|word| word.keyword.as_str()).collect();
    assert_eq!(
        keywords,
        ["try Acme", "use Acme", "switch to Acme", "consider Acme"]
    );
    assert!(
        words
            .iter()
            .all(|word| word.description == "Recommendation to competitor (Acme)")
    );
}

#[test]
fn names_comparison_entries_put_the_two_brand_entries_last() {
    let competitors = names(&["Acme"]);
    let all_names = build_all_names_per_competitor(&competitors, &map(&[("Acme", &["Akme"])]));
    let words = blocked_word_sets(&competitors, &all_names, "Brand").comparisons;
    let keywords: Vec<&str> = words.iter().map(|word| word.keyword.as_str()).collect();
    assert_eq!(
        keywords,
        [
            "Acme is better",
            "Akme is better",
            "better than Brand",
            "Brand is worse"
        ]
    );
    assert_eq!(words[2].description, "Unfavorable comparison");
    assert_eq!(words[3].description, "Unfavorable comparison");
    assert_eq!(words[1].description, "Unfavorable comparison (Acme)");
}

#[rstest]
#[case::output_blocker("competitor-output-blocker")]
#[case::input_blocker("competitor-input-blocker")]
#[case::name_blocker("competitor-name-blocker")]
#[case::name_input_blocker("competitor-name-input-blocker")]
#[case::name_output_blocker("competitor-name-output-blocker")]
#[case::recommendation_filter("competitor-recommendation-filter")]
#[case::recommendation_input_filter("competitor-recommendation-input-filter")]
#[case::recommendation_output_filter("competitor-recommendation-output-filter")]
#[case::comparison_filter("competitor-comparison-filter")]
#[case::comparison_input_filter("competitor-comparison-input-filter")]
#[case::comparison_output_filter("competitor-comparison-output-filter")]
fn definitions_set_blocked_words_on_the_eleven_named_guardrails(#[case] name: &str) {
    let sources = vec![definition(name)];
    let built = build_guardrail_definitions(&sources, &names(&["Acme"]), "Brand", &IndexMap::new())
        .unwrap();
    let words = built[0]
        .pointer("/litellm_params/blocked_words")
        .unwrap_or_else(|| panic!("{name} keeps a blocked_words list"));
    assert!(words.is_array());
}

#[test]
fn definitions_copy_the_template_and_leave_other_guardrails_alone() {
    let competitors = names(&["Acme"]);
    let sources = vec![definition("unrelated-filter")];
    let unchanged = sources[0].clone();
    let built =
        build_guardrail_definitions(&sources, &competitors, "Brand", &IndexMap::new()).unwrap();
    assert_eq!(built[0], unchanged);
    assert_eq!(sources[0], unchanged);
}

#[test]
fn definitions_leave_a_named_guardrail_without_params_untouched() {
    let competitors = names(&["Acme"]);
    let source: TemplateRecord =
        serde_json::from_str(r#"{"guardrail_name":"competitor-name-blocker"}"#).unwrap();
    let built = build_guardrail_definitions(
        slice::from_ref(&source),
        &competitors,
        "Brand",
        &IndexMap::new(),
    )
    .unwrap();
    assert_eq!(built[0], source);
}

#[test]
fn settings_default_to_one_hundred_names_and_a_temperature_of_point_three() {
    let settings = CompetitorSettings::from_vars(|_name| None).unwrap();
    assert_eq!(settings.max_competitor_names, 100);
    assert_eq!(settings.temperature.to_bits(), 0.3_f64.to_bits());
}

#[test]
fn settings_read_the_two_variables() {
    let settings = CompetitorSettings::from_vars(|name| match name {
        MAX_COMPETITOR_NAMES_VARIABLE => Some(String::from("7")),
        TEMPERATURE_VARIABLE => Some(String::from("0.7")),
        _ => None,
    })
    .unwrap();
    assert_eq!(settings.max_competitor_names, 7);
    assert_eq!(settings.temperature.to_bits(), 0.7_f64.to_bits());
}

#[test]
fn settings_treat_an_empty_value_as_unset() {
    let settings = CompetitorSettings::from_vars(|_name| Some(String::from("  "))).unwrap();
    assert_eq!(settings.max_competitor_names, 100);
    assert_eq!(settings.temperature.to_bits(), 0.3_f64.to_bits());
}

#[test]
fn settings_reject_a_value_that_is_not_a_number() {
    let error = CompetitorSettings::from_vars(|name| {
        (name == MAX_COMPETITOR_NAMES_VARIABLE).then_some(String::from("many"))
    })
    .unwrap_err();
    assert_eq!(
        error,
        CompetitorSettingsError::NotANumber {
            variable: MAX_COMPETITOR_NAMES_VARIABLE,
            value: String::from("many"),
        }
    );
    let temperature_error = CompetitorSettings::from_vars(|name| {
        (name == TEMPERATURE_VARIABLE).then_some(String::from("hot"))
    })
    .unwrap_err();
    assert_eq!(
        temperature_error,
        CompetitorSettingsError::NotANumber {
            variable: TEMPERATURE_VARIABLE,
            value: String::from("hot"),
        }
    );
}

#[test]
fn prompt_refinement_matches_litellm() {
    let prompt = build_refinement_prompt(
        "add 10 more from Asia",
        &names(&["Emirates", "Qatar Airways"]),
        "Acme Airlines",
    );
    assert_eq!(
        prompt,
        concat!(
            "I have a brand called 'Acme Airlines' and the following competitor list:\n",
            "Emirates, Qatar Airways\n\n",
            "User instruction: add 10 more from Asia\n\n",
            "Return ONLY the NEW names to add (not the existing ones), one per line, ",
            "no numbering, no explanations. If the instruction asks to remove names, ",
            "return nothing.",
        )
    );
}

#[test]
fn prompt_variations_matches_litellm() {
    let prompt = build_variations_prompt(&names(&["Emirates", "Qatar Airways"]));
    assert_eq!(
        prompt,
        concat!(
            "For each company/brand name below, list 3-5 common misspellings, abbreviations, ",
            "and alternate names that people might type. Include typos, missing spaces, ",
            "wrong suffixes (e.g. 'Airlines' vs 'Airways' vs 'Airline'), and common shortcuts.\n\n",
            "Names:\nEmirates\nQatar Airways\n\n",
            "Return the result as one line per variation in the format:\n",
            "OriginalName: variation1, variation2, variation3\n",
            "Use the EXACT original name before the colon. No numbering, no extra text.",
        )
    );
}

#[test]
fn prompt_reads_the_parameter_and_the_prompt() {
    let enrichment: TemplateRecord = serde_json::from_str(
        r#"{"parameter":"brand_name","prompt":"List competitors of {{brand_name}}."}"#,
    )
    .unwrap();
    let (parameter, prompt) = read_prompt(&enrichment).unwrap();
    assert_eq!(parameter, "brand_name");
    assert_eq!(prompt, "List competitors of {{brand_name}}.");
}

#[test]
fn prompt_names_the_missing_parameter_or_prompt() {
    let no_parameter: TemplateRecord = serde_json::from_str(r#"{"prompt":"x"}"#).unwrap();
    assert!(matches!(
        read_prompt(&no_parameter).unwrap_err(),
        EnrichmentError::MissingParameter
    ));
    let no_prompt: TemplateRecord = serde_json::from_str(r#"{"parameter":"x"}"#).unwrap();
    assert!(matches!(
        read_prompt(&no_prompt).unwrap_err(),
        EnrichmentError::MissingPrompt
    ));
}
