use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::router_compaction::{ContextCompaction, ContextCompactionConfig};
use betterlite_config::types::Config;
use rstest::rstest;

use crate::router_compaction::armings::{Arming, Armings, ArmingsError, ComplexityArming};
use crate::strategy_router_kind::StrategyRouterKind;
use crate::tier_definitions::checks::ClassifierKind;
use crate::tier_definitions::error::{DefinitionConflict, TierDefinitionsError};

const COMPLEXITY: &str = "auto_router/complexity_router";

fn loaded(rows: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("model_list:\n{rows}"))
    .unwrap()
}

fn built(rows: &str) -> Result<Armings, ArmingsError> {
    Armings::from_config(&loaded(rows))
}

fn armings(rows: &str) -> Armings {
    built(rows).unwrap()
}

fn row(name: &str, model: &str, router_config: &str) -> String {
    let block = if router_config.is_empty() {
        String::new()
    } else {
        format!("      complexity_router_config:\n{router_config}")
    };
    format!("  - model_name: {name}\n    litellm_params:\n      model: {model}\n{block}")
}

fn complexity_of(table: &Armings, name: &str) -> ComplexityArming {
    table
        .rows
        .get(name)
        .and_then(|arming| arming.complexity.clone())
        .unwrap()
}

#[test]
fn complexity_marker_arms_its_settings() {
    let config = "        tiers: {COMPLEX: big, MEDIUM: [mid, big], REASONING: big, SIMPLE: small}\n        context_compaction: {model: compactor, trigger_ratio: 0.5, max_tokens: 512}\n        enable_context_window_escalation: true\n";
    let table = armings(&row("auto", COMPLEXITY, config));
    let armed = complexity_of(&table, "auto");
    let expected = ContextCompaction::On(ContextCompactionConfig {
        model: Some(String::from("compactor")),
        trigger_ratio: 0.5_f64,
        max_tokens: 512,
        timeout_seconds: ContextCompactionConfig::default().timeout_seconds,
    });
    assert_eq!(armed.compaction, expected);
    assert_eq!(armed.candidates, ["big", "mid", "small"]);
    assert!(armed.escalation);
    assert_eq!(
        table.rows.get("auto").map(|arming| arming.kind),
        Some(StrategyRouterKind::Complexity)
    );
}

#[rstest]
#[case::false_value("false")]
#[case::null_value("null")]
fn a_disabled_context_compaction_arms_off(#[case] value: &str) {
    let config = format!(
        "        tiers: {{SIMPLE: small, MEDIUM: mid}}\n        context_compaction: {value}\n"
    );
    let table = armings(&row("auto", COMPLEXITY, &config));
    let armed = complexity_of(&table, "auto");
    assert_eq!(armed.compaction, ContextCompaction::Off);
    assert_eq!(armed.candidates, ["mid", "small"]);
    assert!(!armed.escalation);
}

#[test]
fn a_marker_with_no_router_config_arms_the_defaults() {
    let table = armings(&row("auto", COMPLEXITY, ""));
    let armed = complexity_of(&table, "auto");
    assert_eq!(
        armed.compaction,
        ContextCompaction::On(ContextCompactionConfig::default())
    );
    assert!(!armed.candidates.is_empty());
    assert!(!armed.escalation);
}

#[test]
fn a_semantic_marker_is_a_strategy_with_no_compaction() {
    let table = armings(&row("meaning", "auto_router/semantic", ""));
    assert_eq!(
        table.rows.get("meaning"),
        Some(&Arming {
            kind: StrategyRouterKind::Semantic,
            complexity: None,
        })
    );
}

#[test]
fn a_plain_row_has_no_entry() {
    let table = armings(&row("chat", "openai/gpt-4o", ""));
    assert_eq!(table.rows.get("chat"), None);
}

#[test]
fn the_first_of_two_rows_with_one_model_name_wins() {
    let off = "        context_compaction: false\n";
    let table = armings(&format!(
        "{}{}",
        row("auto", COMPLEXITY, off),
        row("auto", COMPLEXITY, "")
    ));
    assert_eq!(
        complexity_of(&table, "auto").compaction,
        ContextCompaction::Off
    );
}

const CUSTOM_TIERS: &str = "        tier_definitions:
          - name: ECO
            description: cheap
          - name: DEEP
            description: hard
        tier_models: {ECO: eco-mini, DEEP: deep-mini}
";

#[test]
fn custom_tiers_without_a_fallback_tier_are_refused() {
    let config = format!(
        "{CUSTOM_TIERS}        classifier_type: llm\n        classifier_llm_config: {{model: judge}}\n"
    );
    let outcome = built(&row("auto", COMPLEXITY, &config));
    let Err(ArmingsError::Tiers { model, source }) = outcome else {
        panic!("custom tiers resolved without a fallback tier");
    };
    assert_eq!(model, "auto");
    assert!(matches!(
        source.as_ref(),
        TierDefinitionsError::FallbackRequired
    ));
}

#[derive(Clone, Copy)]
enum Refusal {
    ClassifierCannotEmit,
    DefaultModelFallback,
}

#[rstest]
#[case::heuristic_classifier("", Refusal::ClassifierCannotEmit)]
#[case::default_model_fallback(
    "        classifier_type: llm\n        classifier_llm_config: {model: judge}\n        classifier_fallback: default_model\n",
    Refusal::DefaultModelFallback
)]
fn custom_tiers_the_classifier_settings_forbid_are_refused(
    #[case] classifier: &str,
    #[case] refusal: Refusal,
) {
    let config = format!("{CUSTOM_TIERS}{classifier}");
    let outcome = built(&row("auto", COMPLEXITY, &config));
    let Err(ArmingsError::Tiers { model, source }) = outcome else {
        panic!("the forbidden classifier settings resolved custom tiers");
    };
    assert_eq!(model, "auto");
    let matched = match refusal {
        Refusal::ClassifierCannotEmit => matches!(
            source.as_ref(),
            TierDefinitionsError::ClassifierCannotEmitTiers { classifier: found }
                if *found == ClassifierKind::Heuristic
        ),
        Refusal::DefaultModelFallback => matches!(
            source.as_ref(),
            TierDefinitionsError::Conflicts { conflicts }
                if matches!(conflicts.as_slice(), [DefinitionConflict::DefaultModelFallback])
        ),
    };
    assert!(matched);
}
