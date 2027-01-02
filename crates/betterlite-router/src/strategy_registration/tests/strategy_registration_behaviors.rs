use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use rust_decimal::Decimal;

use super::{
    complexity, declared, key, quality_default, register, registered_markers, registration, slots,
};
use crate::adaptive_classification::request_type::RequestType;
use crate::complexity_scoring::classify::PromptInput;
use crate::routing_plugins::TierPlugins;
use crate::strategy_registration::Release;
use crate::strategy_registration::complexity::classifier::Classifier;
use crate::strategy_registration::declarations::{
    Declarations, Marker, MarkerDeployment, QualityDeclaration,
};
use crate::strategy_registration::registry::AdaptiveEntry;

mod prompts;

#[test]
fn builds_every_marker() {
    let (registration, _) = registered_markers();
    let published = registration.published.load_full();
    assert_eq!(slots(&published.semantic), [key("semantic", &[])]);
    let semantic = &published.semantic.entries["semantic"][0].strategy.router;
    assert_eq!(semantic.default_decision().model, "fallback");
    assert_eq!(slots(&published.quality), [key("quality", &[])]);
    assert_eq!(slots(&published.adaptive), [key("bandit", &[])]);
    let tiered = &published.complexity.entries["tiered"][0].strategy;
    assert_eq!(tiered.default_model, "middle");
    assert!(matches!(tiered.classifier, Classifier::Scorer(_)));
    assert!(published.deployment_affinity);
    assert_eq!(quality_default(&registration, "quality"), "fallback");
    let AdaptiveEntry::Standalone(selection) = &*published.adaptive.entries["bandit"][0].strategy
    else {
        panic!("the adaptive router is its own entry");
    };
    let snapshot = selection.lock().unwrap().state_snapshot();
    let costs: BTreeMap<String, Decimal> = snapshot.model_costs.into_iter().collect();
    // the first small deployment prices it, and its litellm_params price beats its model_info one
    assert_eq!(
        costs,
        BTreeMap::from([
            ("middle".to_owned(), Decimal::new(5, 6)),
            ("small".to_owned(), Decimal::new(2, 6)),
        ])
    );
    let general = |model: &str| {
        snapshot
            .cells
            .iter()
            .find(|cell| cell.model == model && cell.request_type == RequestType::General)
            .map(|cell| cell.alpha)
    };
    assert_ne!(general("small"), general("middle"));
}

#[rstest]
#[case::explicit_wins(
    "        tiers: {SIMPLE: small, MEDIUM: middle}\n",
    Some("pinned"),
    None,
    "pinned"
)]
#[case::medium_pool_head(
    "        tiers: {SIMPLE: small, MEDIUM: [middle, other]}\n",
    None,
    None,
    "middle"
)]
#[case::simple_without_medium(
    "        tiers: {SIMPLE: small, COMPLEX: big}\n",
    None,
    None,
    "small"
)]
#[case::empty_medium_is_skipped(
    "        tiers: {SIMPLE: small, MEDIUM: []}\n",
    None,
    None,
    "small"
)]
#[case::fallback_tier_first(
    "        classifier_type: llm\n        classifier_llm_config: {model: judge}\n        tier_definitions: [{name: ECO, description: cheap}, {name: DEEP, description: hard}]\n        tiers: {ECO: eco, DEEP: deep}\n",
    None,
    Some("DEEP"),
    "deep"
)]
fn complexity_default_model(
    #[case] config: &str,
    #[case] explicit: Option<&str>,
    #[case] fallback_tier: Option<&str>,
    #[case] expected: &str,
) {
    let (mut deployment, facts) = complexity(config);
    declared(&mut deployment).default_model = explicit.map(str::to_owned);
    declared(&mut deployment).fallback_tier = fallback_tier.map(str::to_owned);
    let registration = registration(true);
    register(&registration, &deployment, &facts).unwrap();
    let published = registration.published.load_full();
    assert_eq!(
        published.complexity.entries["tiered"][0]
            .strategy
            .default_model,
        expected
    );
}

#[rstest]
#[case::heuristic("        classifier_type: heuristic\n", true, "scorer")]
#[case::heuristic_v2(
    "        classifier_type: heuristic_v2\n        heuristic_v2_success_threshold: 0.875\n",
    false,
    "predictor"
)]
#[case::heuristic_first(
    "        classifier_type: heuristic_first\n        heuristic_first_max_tier: SIMPLE\n        classifier_llm_config: {model: judge}\n",
    true,
    "llm"
)]
#[case::llm_with_model(
    "        classifier_type: llm\n        classifier_llm_config: {model: judge}\n",
    true,
    "llm"
)]
#[case::hybrid_with_model(
    "        classifier_type: hybrid\n        hybrid_boundary_margin: 0.1\n        classifier_llm_config: {model: judge}\n",
    true,
    "llm"
)]
#[case::capability(
    "        classifier_type: capability\n        classifier_llm_config: {model: judge}\n        capability_classifier_config: {efficient_tier: SIMPLE, capable_tier: COMPLEX, base_threshold: 0.5}\n",
    true,
    "capability"
)]
fn classifier_choice(#[case] config: &str, #[case] completions: bool, #[case] expected: &str) {
    let (deployment, facts) = complexity(config);
    let registration = registration(completions);
    register(&registration, &deployment, &facts).unwrap();
    let published = registration.published.load_full();
    let built = match &published.complexity.entries["tiered"][0]
        .strategy
        .classifier
    {
        Classifier::Predictor(predictor) => {
            assert_eq!(predictor.predictor.threshold.to_bits(), 0.875_f64.to_bits());
            "predictor"
        }
        Classifier::Scorer(_) => "scorer",
        Classifier::Llm(_) => "llm",
        Classifier::Capability(_) => "capability",
        Classifier::LlmV2(_) => "llm_v2",
        Classifier::Jev(_) => "jev",
    };
    assert_eq!(built, expected);
}

#[test]
fn scorer_uses_configured_signals() {
    let (deployment, facts) = complexity(
        "        custom_dimensions: [{name: biology, weight: 0.5, keywords: [enzyme]}]\n        reminder_markers: [{open: '<note>', close: '</note>'}]\n        return_raw_model_name: true\n        session_affinity_ttl_seconds: 12\n",
    );
    let mut registration = registration(false);
    let timeout = Duration::from_millis(150);
    let plugins = TierPlugins {
        plugins: Vec::new(),
        classifier: None,
        classifier_timeout: timeout,
    };
    registration
        .ports
        .plugins
        .insert(deployment.key.clone(), plugins);
    register(&registration, &deployment, &facts).unwrap();
    let published = registration.published.load_full();
    let strategy = &published.complexity.entries["tiered"][0].strategy;
    let Classifier::Scorer(scorer) = &strategy.classifier else {
        panic!("expected the local scorer");
    };
    let input = PromptInput {
        prompt: "Enzyme",
        system_prompt: None,
    };
    let output = scorer.score_and_classify(&input).unwrap();
    let signals = output.signals;
    assert!(signals.iter().any(|signal| signal == "custom (biology)"));
    assert_eq!(
        strategy.plugins.as_ref().unwrap().classifier_timeout,
        timeout
    );
    assert!(strategy.placement.return_raw_model_name);
    assert_eq!(strategy.sessions.session_affinity_ttl_seconds, 12);
    let markers = strategy.turns.reminder_markers.as_ref().unwrap();
    assert_eq!(markers[0].open, "<note>");
    assert_eq!(markers[0].close, "</note>");
}

#[test]
fn adaptive_complexity_and_pins() {
    let (mut pinned, facts) = complexity(
        "        tiers: {SIMPLE: small, MEDIUM: middle}\n        session_affinity: true\n        deployment_affinity: false\n",
    );
    let (mut adaptive, _) = complexity(
        "        tiers: {SIMPLE: small, MEDIUM: middle}\n        adaptive: true\n        deployment_affinity: false\n",
    );
    pinned.key = key("pinned", &[]);
    adaptive.key = key("adaptive", &["blue"]);
    let registration = registration(false);
    register(&registration, &pinned, &facts).unwrap();
    assert!(registration.published.load_full().deployment_affinity);
    register(&registration, &adaptive, &facts).unwrap();
    registration.finalize_adaptive(&[], &facts).unwrap();
    let first = registration.published.load_full();
    let original = &first.adaptive.entries["adaptive"][0].strategy;
    registration.finalize_adaptive(&[], &facts).unwrap();
    let published = registration.published.load_full();
    assert!(published.deployment_affinity);
    assert_eq!(slots(&published.adaptive), [key("adaptive", &["blue"])]);
    let shared = &published.complexity.entries["adaptive"][0].strategy;
    let joined = &published.adaptive.entries["adaptive"][0].strategy;
    assert!(Arc::ptr_eq(joined, original));
    assert_eq!(shared.model_name, "adaptive");
    let placement = shared.adaptive.as_ref().unwrap();
    let state = placement.lock().unwrap().snapshot().unwrap();
    assert_eq!(state.available_models, ["small", "middle"]);
    let linked = joined.as_ref();
    assert!(matches!(linked, AdaptiveEntry::Complexity(router) if Arc::ptr_eq(router, shared)));
    drop(registration.release(&Release {
        model: &adaptive.model,
        key: &adaptive.key,
    }));
    let remaining = registration.published.load_full();
    assert!(remaining.adaptive.entries.is_empty());
    assert_eq!(slots(&remaining.complexity), [pinned.key]);
}

#[rstest]
#[case::same_pools(
    "        tiers: {SIMPLE: small, MEDIUM: middle}\n        session_affinity: true\n",
    true
)]
#[case::edited_pool("        tiers: {SIMPLE: small, MEDIUM: other}\n", false)]
fn tier_affinity_follows_the_tier_pools(#[case] edit: &str, #[case] same: bool) {
    let affinity = |config: &str| {
        let registration = registration(false);
        let (deployment, facts) = complexity(config);
        register(&registration, &deployment, &facts).unwrap();
        registration.published.load_full().complexity.entries["tiered"][0]
            .strategy
            .tier_affinity_config
            .clone()
    };
    let original = affinity("        tiers: {SIMPLE: small, MEDIUM: middle}\n");
    assert_eq!(original.len(), 64);
    assert_eq!(original == affinity(edit), same);
}

#[tokio::test]
async fn upsert_and_release() {
    let (registration, Declarations { markers, facts }) = registered_markers();
    let named = |name: &str| {
        markers
            .iter()
            .find(|deployment| deployment.key.model_name == name)
            .unwrap()
    };
    let quality = named("quality");
    let edited = MarkerDeployment {
        key: quality.key.clone(),
        model: quality.model.clone(),
        marker: Marker::Quality(QualityDeclaration {
            config: None,
            default_model: Some("edited".to_owned()),
        }),
    };
    let previous = Release {
        model: &quality.model,
        key: &quality.key,
    };
    let replaced = registration
        .upsert(Some(&previous), &edited, &facts)
        .unwrap();
    assert!(replaced.tasks.is_empty());
    assert_eq!(quality_default(&registration, "quality"), "edited");
    let semantic = named("semantic");
    let before = registration.published.load_full();
    let retired = registration.release(&Release {
        model: &semantic.model,
        key: &semantic.key,
    });
    assert_eq!(retired.tasks.len(), 1);
    let tracker = retired.tasks[0].clone();
    retired.drained().await;
    assert!(tracker.is_closed());
    let after = registration.published.load_full();
    assert!(after.semantic.entries.is_empty());
    // a request that loaded the set before the release keeps its router
    assert_eq!(slots(&before.semantic), [key("semantic", &[])]);
}
