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
    Answers, MapVision, Run, Scripted, ScriptedPicker, World, decision, decision_cause,
    decision_field, decision_signals, decision_tier, metadata_chosen, runtime, system_text,
    user_image, user_text, world_with,
};
use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement_gates::error::GateError;
use crate::complexity_scoring::decision::RoutingDecision;
use crate::complexity_scoring::tier::ComplexityTier;

#[derive(Clone, Copy)]
enum Case {
    ImageUpwardOnly,
    ImageSameTierRepick,
    ImagePinRetained,
    ImagePinOverride,
    SameTierHealthRecovery,
    HealthDefaultFallback,
    ContextUpwardKnownFitOnly,
    PluginRejectsDefault,
    PlanFloorRejectsDefault,
    HealthProbeKeepsRetryBookkeeping,
    UnknownProbeFailureStillFinalChecks,
    NativeInputHealthRecovery,
    ModalityGatesOff,
    DefaultFallbackPluginPolicy,
    DefaultFallbackSameModel,
    DefaultFallbackFitRejected,
    DefaultFallbackIneligibleModel,
    DefaultFallbackUnliveModel,
    ImageModelAcceptedNoop,
    NoImageNoop,
    DisplacedDefaultMarker,
    RewriteKeepsPriorFacts,
    HealthPeerNeedsVision,
    DefaultDisplacedByModality,
    HealthStaysInDecidedTier,
    HealthSkipsUnfitPeer,
    HealthDoesNotReprobeRoutedModel,
    HealthUnfitPoolWidensWindow,
    HealthModalityOffIgnoresImage,
    EmptyDefaultModelNotUsed,
    EmptyCauseReadsAsAbsent,
    ModalityWithoutMessagesIsNoop,
}

#[rstest]
#[case::image_upward_only(Case::ImageUpwardOnly)]
#[case::image_same_tier_repick(Case::ImageSameTierRepick)]
#[case::image_pin_retained(Case::ImagePinRetained)]
#[case::image_pin_override(Case::ImagePinOverride)]
#[case::same_tier_health_recovery(Case::SameTierHealthRecovery)]
#[case::health_default_fallback(Case::HealthDefaultFallback)]
#[case::context_upward_known_fit_only(Case::ContextUpwardKnownFitOnly)]
#[case::plugin_rejects_default(Case::PluginRejectsDefault)]
#[case::plan_floor_rejects_default(Case::PlanFloorRejectsDefault)]
#[case::health_probe_keeps_retry_bookkeeping(Case::HealthProbeKeepsRetryBookkeeping)]
#[case::unknown_probe_failure_still_final_checks(Case::UnknownProbeFailureStillFinalChecks)]
#[case::native_input_health_recovery(Case::NativeInputHealthRecovery)]
#[case::modality_gates_off(Case::ModalityGatesOff)]
#[case::default_fallback_plugin_policy(Case::DefaultFallbackPluginPolicy)]
#[case::default_fallback_same_model(Case::DefaultFallbackSameModel)]
#[case::default_fallback_fit_rejected(Case::DefaultFallbackFitRejected)]
#[case::default_fallback_ineligible_model(Case::DefaultFallbackIneligibleModel)]
#[case::default_fallback_unlive_model(Case::DefaultFallbackUnliveModel)]
#[case::image_model_accepted_noop(Case::ImageModelAcceptedNoop)]
#[case::no_image_noop(Case::NoImageNoop)]
#[case::displaced_default_marker(Case::DisplacedDefaultMarker)]
#[case::rewrite_keeps_prior_facts(Case::RewriteKeepsPriorFacts)]
#[case::health_peer_needs_vision(Case::HealthPeerNeedsVision)]
#[case::default_displaced_by_modality(Case::DefaultDisplacedByModality)]
#[case::health_stays_in_decided_tier(Case::HealthStaysInDecidedTier)]
#[case::health_skips_unfit_peer(Case::HealthSkipsUnfitPeer)]
#[case::health_does_not_reprobe_routed_model(Case::HealthDoesNotReprobeRoutedModel)]
#[case::health_unfit_pool_widens_window(Case::HealthUnfitPoolWidensWindow)]
#[case::health_modality_off_ignores_image(Case::HealthModalityOffIgnoresImage)]
#[case::empty_default_model_not_used(Case::EmptyDefaultModelNotUsed)]
#[case::empty_cause_reads_as_absent(Case::EmptyCauseReadsAsAbsent)]
#[case::modality_without_messages_is_noop(Case::ModalityWithoutMessagesIsNoop)]
fn complexity_placement_gates_behaviors(#[case] case: Case) {
    runtime().block_on(run(case));
}

async fn run(case: Case) {
    if matches!(
        case,
        Case::ImageUpwardOnly
            | Case::ImageSameTierRepick
            | Case::ImagePinRetained
            | Case::ImagePinOverride
            | Case::ModalityGatesOff
            | Case::ImageModelAcceptedNoop
            | Case::NoImageNoop
            | Case::DisplacedDefaultMarker
            | Case::RewriteKeepsPriorFacts
            | Case::DefaultDisplacedByModality
            | Case::EmptyCauseReadsAsAbsent
    ) {
        run_modality(case).await;
    } else if matches!(
        case,
        Case::ContextUpwardKnownFitOnly
            | Case::PluginRejectsDefault
            | Case::PlanFloorRejectsDefault
            | Case::DefaultFallbackPluginPolicy
            | Case::DefaultFallbackSameModel
            | Case::DefaultFallbackFitRejected
            | Case::DefaultFallbackIneligibleModel
            | Case::DefaultFallbackUnliveModel
            | Case::EmptyDefaultModelNotUsed
            | Case::ModalityWithoutMessagesIsNoop
    ) {
        run_default(case).await;
    } else {
        run_health(case).await;
    }
}

async fn run_modality(case: Case) {
    match case {
        Case::ImageUpwardOnly => image_upward_only().await,
        Case::ImageSameTierRepick => image_same_tier_repick().await,
        Case::ImagePinRetained => image_pin(false).await,
        Case::ImagePinOverride => image_pin(true).await,
        Case::ModalityGatesOff => modality_gates_off().await,
        Case::ImageModelAcceptedNoop => noop(Noop::Image).await,
        Case::NoImageNoop => noop(Noop::Text).await,
        Case::DisplacedDefaultMarker => displaced_default_marker().await,
        Case::RewriteKeepsPriorFacts => rewrite_keeps_prior_facts().await,
        Case::DefaultDisplacedByModality => default_displaced_by_modality().await,
        Case::EmptyCauseReadsAsAbsent => empty_cause_reads_as_absent().await,
        Case::SameTierHealthRecovery
        | Case::HealthDefaultFallback
        | Case::ContextUpwardKnownFitOnly
        | Case::PluginRejectsDefault
        | Case::PlanFloorRejectsDefault
        | Case::HealthProbeKeepsRetryBookkeeping
        | Case::UnknownProbeFailureStillFinalChecks
        | Case::NativeInputHealthRecovery
        | Case::DefaultFallbackPluginPolicy
        | Case::DefaultFallbackSameModel
        | Case::DefaultFallbackFitRejected
        | Case::DefaultFallbackIneligibleModel
        | Case::DefaultFallbackUnliveModel
        | Case::HealthPeerNeedsVision
        | Case::HealthStaysInDecidedTier
        | Case::HealthSkipsUnfitPeer
        | Case::HealthDoesNotReprobeRoutedModel
        | Case::HealthUnfitPoolWidensWindow
        | Case::HealthModalityOffIgnoresImage
        | Case::EmptyDefaultModelNotUsed
        | Case::ModalityWithoutMessagesIsNoop => (),
    }
}

async fn run_default(case: Case) {
    match case {
        Case::ContextUpwardKnownFitOnly => context_upward_known_fit_only().await,
        Case::PluginRejectsDefault => plugin_rejects_default().await,
        Case::PlanFloorRejectsDefault => plan_floor_rejects_default().await,
        Case::DefaultFallbackPluginPolicy => fallback(FallbackCase::PluginPolicy).await,
        Case::DefaultFallbackSameModel => fallback(FallbackCase::SameModel).await,
        Case::DefaultFallbackFitRejected => fallback(FallbackCase::FitRejected).await,
        Case::DefaultFallbackIneligibleModel => fallback(FallbackCase::Ineligible).await,
        Case::DefaultFallbackUnliveModel => fallback(FallbackCase::Unlive).await,
        Case::EmptyDefaultModelNotUsed => empty_default_model_not_used().await,
        Case::ModalityWithoutMessagesIsNoop => modality_without_messages_is_noop().await,
        Case::ImageUpwardOnly
        | Case::ImageSameTierRepick
        | Case::ImagePinRetained
        | Case::ImagePinOverride
        | Case::SameTierHealthRecovery
        | Case::HealthDefaultFallback
        | Case::HealthProbeKeepsRetryBookkeeping
        | Case::UnknownProbeFailureStillFinalChecks
        | Case::NativeInputHealthRecovery
        | Case::ModalityGatesOff
        | Case::ImageModelAcceptedNoop
        | Case::NoImageNoop
        | Case::DisplacedDefaultMarker
        | Case::RewriteKeepsPriorFacts
        | Case::HealthPeerNeedsVision
        | Case::DefaultDisplacedByModality
        | Case::HealthStaysInDecidedTier
        | Case::HealthSkipsUnfitPeer
        | Case::HealthDoesNotReprobeRoutedModel
        | Case::HealthUnfitPoolWidensWindow
        | Case::HealthModalityOffIgnoresImage
        | Case::EmptyCauseReadsAsAbsent => (),
    }
}

async fn run_health(case: Case) {
    match case {
        Case::SameTierHealthRecovery => same_tier_health_recovery().await,
        Case::HealthDefaultFallback => health_default_fallback().await,
        Case::HealthProbeKeepsRetryBookkeeping => health_probe_keeps_retry_bookkeeping().await,
        Case::UnknownProbeFailureStillFinalChecks => unknown_fault_reads_live().await,
        Case::NativeInputHealthRecovery => native_input_health_recovery().await,
        Case::HealthPeerNeedsVision => health_peer(PeerCase::TextPeer).await,
        Case::HealthStaysInDecidedTier => health_stays(StayCase::DecidedTierOnly).await,
        Case::HealthSkipsUnfitPeer => health_window(WindowCase::SkipsUnfitPeer).await,
        Case::HealthDoesNotReprobeRoutedModel => {
            health_stays(StayCase::RoutedModelNotReprobed).await;
        }
        Case::HealthUnfitPoolWidensWindow => health_window(WindowCase::WidensWindow).await,
        Case::HealthModalityOffIgnoresImage => health_peer(PeerCase::ImageIgnored).await,
        Case::ImageUpwardOnly
        | Case::ImageSameTierRepick
        | Case::ImagePinRetained
        | Case::ImagePinOverride
        | Case::ContextUpwardKnownFitOnly
        | Case::PluginRejectsDefault
        | Case::PlanFloorRejectsDefault
        | Case::ModalityGatesOff
        | Case::DefaultFallbackPluginPolicy
        | Case::DefaultFallbackSameModel
        | Case::DefaultFallbackFitRejected
        | Case::DefaultFallbackIneligibleModel
        | Case::DefaultFallbackUnliveModel
        | Case::ImageModelAcceptedNoop
        | Case::NoImageNoop
        | Case::DisplacedDefaultMarker
        | Case::RewriteKeepsPriorFacts
        | Case::DefaultDisplacedByModality
        | Case::EmptyDefaultModelNotUsed
        | Case::EmptyCauseReadsAsAbsent
        | Case::ModalityWithoutMessagesIsNoop => (),
    }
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
