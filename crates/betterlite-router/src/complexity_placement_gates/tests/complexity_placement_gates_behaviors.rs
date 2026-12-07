use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;

use super::support::{
    Answer, Answers, MapVision, Run, Scripted, ScriptedPicker, World, context_escalated, decision,
    decision_cause, decision_field, decision_signals, decision_tier, fit, kwargs, metadata_chosen,
    runtime, system_text, user_image, user_text,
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
    match case {
        Case::ImageUpwardOnly => image_upward_only().await,
        Case::ImageSameTierRepick => image_same_tier_repick().await,
        Case::ImagePinRetained => image_pin_retained().await,
        Case::ImagePinOverride => image_pin_override().await,
        Case::SameTierHealthRecovery => same_tier_health_recovery().await,
        Case::HealthDefaultFallback => health_default_fallback().await,
        Case::ContextUpwardKnownFitOnly => context_upward_known_fit_only().await,
        Case::PluginRejectsDefault => plugin_rejects_default().await,
        Case::PlanFloorRejectsDefault => plan_floor_rejects_default().await,
        Case::HealthProbeKeepsRetryBookkeeping => health_probe_keeps_retry_bookkeeping().await,
        Case::UnknownProbeFailureStillFinalChecks => unknown_fault_reads_live().await,
        Case::NativeInputHealthRecovery => native_input_health_recovery().await,
        Case::ModalityGatesOff => modality_gates_off().await,
        Case::DefaultFallbackPluginPolicy => fallback(FallbackCase::PluginPolicy).await,
        Case::DefaultFallbackSameModel => fallback(FallbackCase::SameModel).await,
        Case::DefaultFallbackFitRejected => fallback(FallbackCase::FitRejected).await,
        Case::DefaultFallbackIneligibleModel => fallback(FallbackCase::Ineligible).await,
        Case::DefaultFallbackUnliveModel => fallback(FallbackCase::Unlive).await,
        Case::ImageModelAcceptedNoop => noop(Noop::Image).await,
        Case::NoImageNoop => noop(Noop::Text).await,
        Case::DisplacedDefaultMarker => displaced_default_marker().await,
        Case::RewriteKeepsPriorFacts => rewrite_keeps_prior_facts().await,
        Case::HealthPeerNeedsVision => health_peer_needs_vision().await,
        Case::DefaultDisplacedByModality => default_displaced_by_modality().await,
        Case::HealthStaysInDecidedTier => health_stays_in_decided_tier().await,
        Case::HealthSkipsUnfitPeer => health_skips_unfit_peer().await,
        Case::HealthDoesNotReprobeRoutedModel => health_does_not_reprobe_routed_model().await,
        Case::HealthUnfitPoolWidensWindow => health_unfit_pool_widens_window().await,
        Case::HealthModalityOffIgnoresImage => health_modality_off_ignores_image().await,
        Case::EmptyDefaultModelNotUsed => empty_default_model_not_used().await,
        Case::EmptyCauseReadsAsAbsent => empty_cause_reads_as_absent().await,
        Case::ModalityWithoutMessagesIsNoop => modality_without_messages_is_noop().await,
    }
}

fn world_with(tiers: &[(&str, &[&str])], deployments: &[(&str, Option<bool>)]) -> World {
    let mut world = World::new();
    for (name, models) in tiers {
        world.tier(name, models);
    }
    for (model, vision) in deployments {
        world.deployment(model, *vision);
    }
    world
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

fn pin_run<'run>(
    world: &'run World,
    picker: &'run ScriptedPicker,
    answers: &'run Answers,
    vision: &'run MapVision,
) -> Run<'run> {
    Run::new(world, picker, answers, vision)
        .model("text-medium")
        .decision(decision(
            "text-medium",
            Some("MEDIUM"),
            "session_affinity_pin",
        ))
        .resolved(vec![user_image()])
}

async fn pin_response<'run>(
    world: &'run World,
    picker: &'run ScriptedPicker,
    answers: &'run Answers,
    vision: &'run MapVision,
) -> PreRoutingResponse {
    let mut run = pin_run(world, picker, answers, vision);
    run.modality().await.unwrap()
}

async fn image_pin_retained() {
    let world = vision_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let response = pin_response(&world, &picker, &answers, &vision).await;
    assert!(picker.calls().is_empty());
    assert_eq!(response.model, "text-medium");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("session_affinity_pin")
    );
}

async fn image_pin_override() {
    let mut world = vision_world();
    world.pin_override();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision-reasoning")]);
    let answers = Answers::new(&[]);
    let response = pin_response(&world, &picker, &answers, &vision).await;
    assert_eq!(
        decision_signals(&response),
        ["modality:image", "modality_escalated_from:MEDIUM"]
    );
    assert_eq!(response.model, "vision-reasoning");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("modality_pin_override")
    );
}

fn recovery_world() -> World {
    world_with(
        &[("SIMPLE", &["small", "other"])],
        &[("small", Some(false)), ("other", Some(true))],
    )
}

async fn same_tier_health_recovery() {
    let world = recovery_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("other")]);
    let answers = Answers::new(&[("small", Answer::NoHealthy), ("other", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("small")
        .decision(decision("small", Some("SIMPLE"), "heuristic_scorer"))
        .ttl(3600)
        .kwargs(metadata_chosen("small"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "other");
    assert_eq!(decision_tier(&response).as_deref(), Some("SIMPLE"));
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_failover")
    );
    assert_eq!(decision_signals(&response), vec!["health_displaced:small"]);
    assert_eq!(response.session_affinity_ttl_seconds, Some(3600));
    assert_eq!(run.kwargs, metadata_chosen("other"));
    let picks = picker.calls();
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0].resolved, Some(1));
    let calls = answers.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].group, "small");
    assert_eq!(calls[1].group, "other");
    assert!(calls.iter().all(|call| call.health_check_probe));
}

async fn health_default_fallback() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down"])
        .deployment("down", Some(false))
        .deployment("backup", Some(true))
        .default_model("backup");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("backup", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "backup");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_default_fallback")
    );
    assert_eq!(decision_signals(&response), vec!["health_displaced:down"]);
    assert!(decision_tier(&response).is_none());
    let calls = answers.calls();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.group.as_str())
            .collect::<Vec<_>>(),
        vec!["down", "backup"]
    );
    assert!(picker.calls().is_empty());
}

fn context_upward_world() -> World {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["simple-a"])
        .tier(
            "MEDIUM",
            &["medium-fits", "medium-unknown", "medium-narrow"],
        )
        .deployment("simple-a", None)
        .deployment("medium-fits", None)
        .deployment("medium-unknown", None)
        .deployment("medium-narrow", None);
    world
}

async fn context_upward_known_fit_only() {
    let world = context_upward_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("medium-fits")]);
    let answers = Answers::new(&[
        ("simple-a", Answer::NoHealthy),
        ("medium-fits", Answer::Live),
    ]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("simple-a")
        .decision(context_escalated(
            decision("simple-a", Some("SIMPLE"), "heuristic_scorer"),
            "SIMPLE",
        ))
        .fit(fit(
            &[
                ("medium-fits", Some(106), false),
                ("medium-unknown", Some(106), true),
                ("medium-narrow", Some(105), false),
            ],
            100,
        ));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "medium-fits");
    assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
    let calls = picker.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].allowed, vec!["medium-fits"]);
    assert_eq!(
        answers
            .calls()
            .iter()
            .map(|call| call.group.as_str())
            .collect::<Vec<_>>(),
        vec!["simple-a", "medium-fits"]
    );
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

async fn health_probe_keeps_retry_bookkeeping() {
    let mut world = World::new();
    world.tier("SIMPLE", &["live"]).deployment("live", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::popping(&[("live", Answer::Live)]);
    let bookkeeping = kwargs(&[
        ("_target_order", Json::Text("kept".to_owned())),
        ("metadata", Json::Object(indexmap_object("session_id"))),
    ]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("live")
        .decision(decision("live", Some("SIMPLE"), "heuristic_scorer"))
        .kwargs(bookkeeping.clone());
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "live");
    assert_eq!(run.kwargs, bookkeeping);
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].request_kwargs.get("_target_order").is_none());
    assert!(calls[0].request_kwargs.get("metadata").is_some());
}

async fn unknown_fault_reads_live() {
    let mut world = World::new();
    world.tier("SIMPLE", &["flaky"]).deployment("flaky", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("flaky", Answer::Unknown)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("flaky")
        .decision(decision("flaky", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "flaky");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "flaky");
}

async fn native_input_health_recovery() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["native", "other"])
        .deployment("native", None)
        .deployment("other", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("other")]);
    let answers = Answers::new(&[("native", Answer::NoHealthy), ("other", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("native")
        .decision(decision("native", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![])
        .input(Json::Text("draw me a chart".to_owned()));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "other");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_failover")
    );
    let calls = answers.calls();
    assert_eq!(calls[0].group, "native");
    assert_eq!(calls[1].group, "other");
    assert_eq!(
        calls[1].input,
        Some(Json::Text("draw me a chart".to_owned()))
    );
    assert_eq!(calls[1].messages, Some(vec![]));
    let picks = picker.calls();
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0].resolved, None);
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

fn indexmap_object(session: &str) -> indexmap::IndexMap<String, Json> {
    let mut metadata = indexmap::IndexMap::new();
    metadata.insert("session_id".to_owned(), Json::Text(session.to_owned()));
    metadata
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FallbackCase {
    PluginPolicy,
    SameModel,
    FitRejected,
    Ineligible,
    Unlive,
}

#[derive(Clone, Copy)]
enum Layer {
    Plain,
    Plugins,
    Modality,
}

// one health-default fallback case: its world, its scripted answers and the probes it must make
#[derive(Clone, Copy)]
struct FallbackSetup {
    layer: Layer,
    down_vision: Option<bool>,
    default_model: &'static str,
    down_answer: Answer,
    backup: Option<(&'static str, Option<bool>, Answer)>,
    fit: Option<u64>,
    image: bool,
    calls: usize,
}

const FALLBACK_SETUPS: [(FallbackCase, FallbackSetup); 5] = [
    (
        FallbackCase::PluginPolicy,
        FallbackSetup {
            layer: Layer::Plugins,
            down_vision: None,
            default_model: "backup",
            down_answer: Answer::NoHealthy,
            backup: Some(("backup", None, Answer::Live)),
            fit: None,
            image: false,
            calls: 1,
        },
    ),
    (
        FallbackCase::SameModel,
        FallbackSetup {
            layer: Layer::Plain,
            down_vision: None,
            default_model: "down",
            down_answer: Answer::NoHealthyOnce,
            backup: None,
            fit: None,
            image: false,
            calls: 1,
        },
    ),
    (
        FallbackCase::FitRejected,
        FallbackSetup {
            layer: Layer::Plain,
            down_vision: None,
            default_model: "narrow",
            down_answer: Answer::NoHealthy,
            backup: Some(("narrow", None, Answer::Live)),
            fit: Some(105),
            image: false,
            calls: 1,
        },
    ),
    (
        FallbackCase::Ineligible,
        FallbackSetup {
            layer: Layer::Modality,
            down_vision: Some(true),
            default_model: "text-backup",
            down_answer: Answer::NoHealthy,
            backup: Some(("text-backup", Some(false), Answer::Live)),
            fit: None,
            image: true,
            calls: 1,
        },
    ),
    (
        FallbackCase::Unlive,
        FallbackSetup {
            layer: Layer::Plain,
            down_vision: None,
            default_model: "backup",
            down_answer: Answer::NoHealthy,
            backup: Some(("backup", None, Answer::NoHealthy)),
            fit: None,
            image: false,
            calls: 2,
        },
    ),
];

fn fallback_world(setup: &FallbackSetup) -> World {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down"])
        .deployment("down", setup.down_vision);
    if let Some((name, vision, _)) = setup.backup {
        world.deployment(name, vision);
    }
    world.default_model(setup.default_model);
    if matches!(setup.layer, Layer::Plugins) {
        world.plugins();
    }
    if matches!(setup.layer, Layer::Modality) {
        world.modality();
    }
    world
}

async fn fallback(case: FallbackCase) {
    let (_, setup) = FALLBACK_SETUPS
        .iter()
        .find(|(kind, _)| *kind == case)
        .expect("every fallback case has a setup");
    let world = fallback_world(setup);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let mut pairs = vec![("down", setup.down_answer)];
    if let Some((name, _, answer)) = setup.backup {
        pairs.push((name, answer));
    }
    let answers = Answers::new(&pairs);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"));
    if let Some(window) = setup.fit {
        run = run.fit(fit(&[("narrow", Some(window), false)], 100));
    }
    if setup.image {
        run = run.resolved(vec![user_image()]);
    }
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "down");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert_eq!(answers.calls().len(), setup.calls);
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

async fn health_peer_needs_vision() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down", "text-peer"])
        .deployment("down", Some(false))
        .deployment("text-peer", Some(false));
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("text-peer")]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("text-peer", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "text-peer");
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

async fn health_stays_in_decided_tier() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down"])
        .tier("MEDIUM", &["mid"])
        .deployment("down", None)
        .deployment("mid", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("mid")]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("mid", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "down");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert!(picker.calls().is_empty());
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "down");
}

async fn health_skips_unfit_peer() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down", "narrow"])
        .deployment("down", None)
        .deployment("narrow", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("narrow")]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("narrow", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"))
        .fit(fit(&[("narrow", Some(105), false)], 100));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "down");
    assert!(picker.calls().is_empty());
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "down");
}

async fn health_unfit_pool_widens_window() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down", "narrow"])
        .tier("MEDIUM", &["mid"])
        .deployment("down", None)
        .deployment("narrow", None)
        .deployment("mid", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("mid")]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("mid", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"))
        .fit(fit(
            &[("narrow", Some(105), false), ("mid", Some(200), false)],
            100,
        ));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "mid");
    assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_failover")
    );
    assert_eq!(decision_signals(&response), vec!["health_displaced:down"]);
}

async fn health_does_not_reprobe_routed_model() {
    let mut world = World::new();
    world.tier("SIMPLE", &["down"]).deployment("down", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("down")]);
    let answers = Answers::new(&[("down", Answer::NoHealthyOnce)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "down");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert!(picker.calls().is_empty());
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "down");
}

async fn health_modality_off_ignores_image() {
    let world = world_with(
        &[("SIMPLE", &["down", "text-peer"])],
        &[("down", Some(false)), ("text-peer", Some(false))],
    );
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("text-peer")]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("text-peer", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "text-peer");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_failover")
    );
}

async fn empty_default_model_not_used() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down"])
        .deployment("down", None)
        .default_model("");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("down", Answer::NoHealthy)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "down");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "down");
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
