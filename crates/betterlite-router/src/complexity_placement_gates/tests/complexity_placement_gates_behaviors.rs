use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;

use super::health_gate_cases::{
    FallbackCase, PeerCase, StayCase, WindowCase, context_upward_known_fit_only,
    empty_default_model_not_used, fallback, health_default_fallback, health_peer,
    health_probe_keeps_retry_bookkeeping, health_stays, health_window,
    native_input_health_recovery, same_tier_health_recovery, unknown_fault_reads_live,
};
use super::support::{
    Answers, CaseTask, MapVision, Run, Scripted, ScriptedPicker, World, decision, decision_cause,
    decision_field, decision_signals, decision_tier, metadata_chosen, runtime, system_text,
    user_image, user_text, world_with,
};
use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement_gates::error::GateError;
use crate::complexity_scoring::decision::RoutingDecision;
use crate::complexity_scoring::tier::ComplexityTier;

#[rstest]
#[case::image_upward_only(Box::pin(image_upward_only()))]
#[case::image_same_tier_repick(Box::pin(image_same_tier_repick()))]
#[case::image_pin_retained(Box::pin(image_pin(false)))]
#[case::image_pin_override(Box::pin(image_pin(true)))]
#[case::same_tier_health_recovery(Box::pin(same_tier_health_recovery()))]
#[case::health_default_fallback(Box::pin(health_default_fallback()))]
#[case::context_upward_known_fit_only(Box::pin(context_upward_known_fit_only()))]
#[case::plugin_rejects_default(Box::pin(plugin_rejects_default()))]
#[case::plan_floor_rejects_default(Box::pin(plan_floor_rejects_default()))]
#[case::health_probe_keeps_retry_bookkeeping(Box::pin(health_probe_keeps_retry_bookkeeping()))]
#[case::unknown_probe_failure_still_final_checks(Box::pin(unknown_fault_reads_live()))]
#[case::native_input_health_recovery(Box::pin(native_input_health_recovery()))]
#[case::modality_gates_off(Box::pin(modality_gates_off()))]
#[case::default_fallback_plugin_policy(Box::pin(fallback(FallbackCase::PluginPolicy)))]
#[case::default_fallback_same_model(Box::pin(fallback(FallbackCase::SameModel)))]
#[case::default_fallback_fit_rejected(Box::pin(fallback(FallbackCase::FitRejected)))]
#[case::default_fallback_ineligible_model(Box::pin(fallback(FallbackCase::Ineligible)))]
#[case::default_fallback_unlive_model(Box::pin(fallback(FallbackCase::Unlive)))]
#[case::image_model_accepted_noop(Box::pin(noop(Noop::Image)))]
#[case::no_image_noop(Box::pin(noop(Noop::Text)))]
#[case::displaced_default_marker(Box::pin(displaced_default_marker()))]
#[case::rewrite_keeps_prior_facts(Box::pin(rewrite_keeps_prior_facts()))]
#[case::health_peer_needs_vision(Box::pin(health_peer(PeerCase::TextPeer)))]
#[case::default_displaced_by_modality(Box::pin(default_displaced_by_modality()))]
#[case::health_stays_in_decided_tier(Box::pin(health_stays(StayCase::DecidedTierOnly)))]
#[case::health_skips_unfit_peer(Box::pin(health_window(WindowCase::SkipsUnfitPeer)))]
#[case::health_does_not_reprobe_routed_model(Box::pin(health_stays(
    StayCase::RoutedModelNotReprobed
)))]
#[case::health_unfit_pool_widens_window(Box::pin(health_window(WindowCase::WidensWindow)))]
#[case::health_modality_off_ignores_image(Box::pin(health_peer(PeerCase::ImageIgnored)))]
#[case::empty_default_model_not_used(Box::pin(empty_default_model_not_used()))]
#[case::empty_cause_reads_as_absent(Box::pin(empty_cause_reads_as_absent()))]
#[case::modality_without_messages_is_noop(Box::pin(modality_without_messages_is_noop()))]
fn complexity_placement_gates_behaviors(#[case] task: CaseTask) {
    runtime().block_on(task);
}

fn vision_world() -> World {
    let tiers: &[(&str, &[&str])] = &[
        ("SIMPLE", &["vision-simple"]),
        ("MEDIUM", &["text-medium"]),
        ("REASONING", &["vision-reasoning"]),
    ];
    let deployments: &[(&str, Option<bool>)] = &[
        ("vision-simple", Some(true)),
        ("text-medium", Some(false)),
        ("vision-reasoning", Some(true)),
    ];
    let mut world = world_with(tiers, deployments);
    world.modality();
    world
}

async fn image_upward_only() {
    let world = vision_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision-reasoning")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-medium")
        .decision(decision("text-medium", Some("MEDIUM"), "heuristic_scorer"))
        .resolved(vec![user_image()])
        .kwargs(metadata_chosen("text-medium"));
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision-reasoning");
    assert_eq!(decision_tier(&response).as_deref(), Some("REASONING"));
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("modality_escalation")
    );
    assert_eq!(
        decision_signals(&response),
        vec!["modality:image", "modality_escalated_from:MEDIUM"]
    );
    let calls = picker.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tier, "REASONING");
    assert_eq!(calls[0].allowed, vec!["vision-reasoning"]);
    assert_eq!(run.kwargs, metadata_chosen("vision-reasoning"));
    assert_eq!(response.session_affinity_ttl_seconds, None);
    assert!(answers.calls().is_empty());
}

async fn image_same_tier_repick() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["text-a", "vision-b"])
        .deployment("text-a", Some(false))
        .deployment("vision-b", Some(true));
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision-b")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-a")
        .decision(decision("text-a", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision-b");
    assert_eq!(decision_tier(&response).as_deref(), Some("SIMPLE"));
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert_eq!(decision_signals(&response), vec!["modality:image"]);
}

fn pin_world(overridden: bool) -> World {
    let mut world = vision_world();
    if overridden {
        world.pin_override();
    }
    world
}

async fn image_pin(overridden: bool) {
    let world = pin_world(overridden);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(if overridden {
        vec![Scripted::Model("vision-reasoning")]
    } else {
        vec![]
    });
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-medium")
        .decision(decision(
            "text-medium",
            Some("MEDIUM"),
            "session_affinity_pin",
        ))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    let picks = picker.calls();
    if overridden {
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].tier, "REASONING");
        assert_eq!(response.model, "vision-reasoning");
        assert_eq!(
            decision_signals(&response),
            ["modality:image", "modality_escalated_from:MEDIUM"]
        );
        assert_eq!(
            decision_cause(&response).as_deref(),
            Some("modality_pin_override")
        );
    } else {
        assert!(picks.is_empty());
        assert_eq!(response.model, "text-medium");
        assert_eq!(
            decision_cause(&response).as_deref(),
            Some("session_affinity_pin")
        );
    }
}

async fn plugin_rejects_default() {
    let mut world = World::new();
    world
        .modality()
        .plugins()
        .tier("SIMPLE", &["text-model"])
        .deployment("text-model", Some(false))
        .deployment("vision-default", Some(true))
        .default_model("vision-default");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-model")
        .decision(decision("text-model", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let error = run.modality().await.unwrap_err();
    assert!(matches!(error, GateError::NoVisionCandidate { .. }));
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.error_type(), "BadRequestError");
    assert!(
        error
            .to_string()
            .contains("Tiers checked: SIMPLE, MEDIUM, COMPLEX, REASONING.")
    );
    assert!(picker.calls().is_empty());
}

async fn plan_floor_rejects_default() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["text-model"])
        .tier("MEDIUM", &["text-up"])
        .deployment("text-model", Some(false))
        .deployment("text-up", Some(false))
        .deployment("vision-default", Some(true))
        .default_model("vision-default");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-model")
        .decision(decision("text-model", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![
            system_text("You are currently running in \"Plan\" mode."),
            user_image(),
        ])
        .plan_floor("MEDIUM");
    let error = run.modality().await.unwrap_err();
    assert!(matches!(error, GateError::NoVisionCandidate { .. }));
    assert!(picker.calls().is_empty());
}

async fn modality_gates_off() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["text-model"])
        .deployment("text-model", Some(false));
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-model")
        .decision(decision("text-model", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "text-model");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert!(picker.calls().is_empty());
}

#[derive(Clone, Copy)]
enum Noop {
    Image,
    Text,
}

// an image request no deployment can take, and a text request that never asks for one
async fn noop(case: Noop) {
    let (model, tier, resolved, script) = match case {
        Noop::Image => ("vision-simple", "SIMPLE", user_image(), vec![]),
        Noop::Text => (
            "text-medium",
            "MEDIUM",
            user_text("hello"),
            vec![Scripted::Model("vision-reasoning")],
        ),
    };
    let world = vision_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(script);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model(model)
        .decision(decision(model, Some(tier), "heuristic_scorer"))
        .resolved(vec![resolved]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, model);
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert!(picker.calls().is_empty());
}

async fn displaced_default_marker() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["vision-simple"])
        .tier("MEDIUM", &["text-medium"])
        .tier("REASONING", &["vision-reasoning"])
        .deployment("vision-simple", Some(true))
        .deployment("text-medium", Some(false))
        .deployment("vision-reasoning", Some(true))
        .default_model("text-medium");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision-reasoning")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-medium")
        .decision(decision("text-medium", Some("MEDIUM"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision-reasoning");
    assert_eq!(
        decision_signals(&response),
        vec!["modality:image", "modality_escalated_from:MEDIUM"]
    );
}

fn prior_decision(state: (bool, bool)) -> RoutingDecision {
    let (conversation, escalated) = state;
    let mut record = decision("text-medium", Some("MEDIUM"), "heuristic_scorer");
    record.insert(
        "score".to_owned(),
        Json::Number(Number::from_f64(0.42_f64).unwrap()),
    );
    record.insert(
        "signals".to_owned(),
        Json::List(vec![Json::Text("prior_signal".to_owned())]),
    );
    record.insert(
        "conversation_continuing".to_owned(),
        Json::Bool(conversation),
    );
    record.insert(
        "escalation_keyword".to_owned(),
        Json::Text("bump".to_owned()),
    );
    record.insert("escalated".to_owned(), Json::Bool(escalated));
    record.insert("matched_keyword".to_owned(), Json::Text("match".to_owned()));
    record.insert("classifier_model".to_owned(), Json::Text("cls".to_owned()));
    record.insert(
        "classifier_cost".to_owned(),
        Json::Number(Number::from(1_u64)),
    );
    record.insert(
        "context_escalation_original_tier".to_owned(),
        Json::Text("SIMPLE".to_owned()),
    );
    record
}

async fn rewrite_keeps_prior_facts() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["vision-simple"])
        .tier("MEDIUM", &["text-medium"])
        .tier("REASONING", &["vision-reasoning"])
        .deployment("vision-simple", Some(true))
        .deployment("text-medium", Some(false))
        .deployment("vision-reasoning", Some(true));
    world
        .tiers
        .labels
        .insert(ComplexityTier::Reasoning, "deep".to_owned());
    for (conversation, escalated) in [(false, false), (true, true)] {
        let vision = MapVision::new(&[]);
        let picker = ScriptedPicker::new(vec![Scripted::Model("vision-reasoning")]);
        let answers = Answers::new(&[]);
        let mut run = Run::new(&world, &picker, &answers, &vision)
            .model("text-medium")
            .decision(prior_decision((conversation, escalated)))
            .resolved(vec![user_image()]);
        let response = run.modality().await.unwrap();
        assert_prior_facts(&response, (conversation, escalated));
    }
}

fn assert_prior_facts(response: &PreRoutingResponse, state: (bool, bool)) {
    let (conversation, escalated) = state;
    let expected = [
        ("tier_label", Json::Text("deep".to_owned())),
        ("score", Json::Number(Number::from_f64(0.42_f64).unwrap())),
        (
            "signals",
            Json::List(vec![
                Json::Text("prior_signal".to_owned()),
                Json::Text("modality:image".to_owned()),
                Json::Text("modality_escalated_from:MEDIUM".to_owned()),
            ]),
        ),
        ("conversation_continuing", Json::Bool(conversation)),
        ("escalation_keyword", Json::Text("bump".to_owned())),
        ("escalated", Json::Bool(escalated)),
        ("matched_keyword", Json::Text("match".to_owned())),
        ("classifier_model", Json::Text("cls".to_owned())),
        (
            "classifier_cost",
            Json::Number(Number::from_f64(1.0_f64).unwrap()),
        ),
        ("context_escalated", Json::Bool(true)),
        (
            "context_escalation_original_tier",
            Json::Text("SIMPLE".to_owned()),
        ),
    ];
    for (field, value) in expected {
        assert_eq!(decision_field(response, field), Some(value), "{field}");
    }
}

async fn default_displaced_by_modality() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["vision-simple"])
        .deployment("vision-simple", Some(true))
        .deployment("text-default", Some(false))
        .default_model("text-default");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision-simple")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-default")
        .decision(decision("text-default", None, "default_model_fallback"))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision-simple");
    assert_eq!(decision_tier(&response).as_deref(), Some("SIMPLE"));
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("modality_escalation")
    );
    assert_eq!(
        decision_signals(&response),
        vec!["modality:image", "modality_displaced_default_model"]
    );
}

async fn empty_cause_reads_as_absent() {
    let world = vision_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision-reasoning")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-medium")
        .decision(decision("text-medium", Some("MEDIUM"), ""))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision-reasoning");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("modality_escalation")
    );
}

async fn modality_without_messages_is_noop() {
    let world = vision_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-medium")
        .decision(decision("text-medium", Some("MEDIUM"), "heuristic_scorer"))
        .resolved(vec![]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "text-medium");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert!(picker.calls().is_empty());
}
