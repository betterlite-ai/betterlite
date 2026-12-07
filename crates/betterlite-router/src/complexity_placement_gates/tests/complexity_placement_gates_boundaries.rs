use std::time::Duration;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use rstest::rstest;
use tokio::time::Instant;

use super::support::{
    Answer, Answers, MapVision, Run, Scripted, ScriptedPicker, World, context_escalated, decision,
    decision_cause, decision_tier, fit, runtime, system_text, user_image,
};
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement_gates::eligibility::{ProbeBatch, can_serve_all};
use crate::complexity_placement_gates::error::{GateError, PickError};
use crate::complexity_placement_gates::vision::{
    CatalogVision, Verdict, VisionLookup, model_declares_vision_support,
};
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::router_predicates::JsonMap;

#[derive(Clone, Copy)]
enum Case {
    NoVisionCandidateExact,
    UnknownCause,
    PickerRefusedContinuesToDefault,
    PickerDrawFails,
    PlacementPickerDelegates,
    ExpiredDeadlineReadsAsCapacity,
    CancelledGateDropsProbe,
    SemaphoreBoundsFanOut,
    KnownFitAtBoundary,
    KnownFitJustPastBoundary,
    MixedGroupDisqualified,
    DeclarationOverridesMap,
    DeclaresVisionSupport,
    HealthWithoutDecision,
    UnknownDecidedTier,
    EmptyCandidatePool,
    EligibleFilterSkipsTextPeer,
    HealthPlanFloorRejectsDefault,
    PlanOffDefaultUsed,
    ProbeErrorMatrix,
    HealthStartAtDecidedTier,
    ContextOnlyPeerFilter,
}

#[rstest]
#[case::no_vision_candidate_exact(Case::NoVisionCandidateExact)]
#[case::unknown_cause(Case::UnknownCause)]
#[case::picker_refused_continues_to_default(Case::PickerRefusedContinuesToDefault)]
#[case::picker_draw_fails(Case::PickerDrawFails)]
#[case::placement_picker_delegates(Case::PlacementPickerDelegates)]
#[case::expired_deadline_reads_as_capacity(Case::ExpiredDeadlineReadsAsCapacity)]
#[case::cancelled_gate_drops_probe(Case::CancelledGateDropsProbe)]
#[case::semaphore_bounds_fan_out(Case::SemaphoreBoundsFanOut)]
#[case::known_fit_at_boundary(Case::KnownFitAtBoundary)]
#[case::known_fit_just_past_boundary(Case::KnownFitJustPastBoundary)]
#[case::mixed_group_disqualified(Case::MixedGroupDisqualified)]
#[case::declaration_overrides_map(Case::DeclarationOverridesMap)]
#[case::declares_vision_support(Case::DeclaresVisionSupport)]
#[case::health_without_decision(Case::HealthWithoutDecision)]
#[case::unknown_decided_tier(Case::UnknownDecidedTier)]
#[case::empty_candidate_pool(Case::EmptyCandidatePool)]
#[case::eligible_filter_skips_text_peer(Case::EligibleFilterSkipsTextPeer)]
#[case::health_plan_floor_rejects_default(Case::HealthPlanFloorRejectsDefault)]
#[case::plan_off_default_used(Case::PlanOffDefaultUsed)]
#[case::probe_error_matrix(Case::ProbeErrorMatrix)]
#[case::health_start_at_decided_tier(Case::HealthStartAtDecidedTier)]
#[case::context_only_peer_filter(Case::ContextOnlyPeerFilter)]
fn complexity_placement_gates_boundaries(#[case] case: Case) {
    runtime().block_on(run(case));
}

async fn run(case: Case) {
    match case {
        Case::NoVisionCandidateExact => no_vision_candidate_exact().await,
        Case::UnknownCause => unknown_cause().await,
        Case::PickerRefusedContinuesToDefault => picker_refused_continues_to_default().await,
        Case::PickerDrawFails => picker_draw_fails().await,
        Case::PlacementPickerDelegates => placement_picker_delegates().await,
        Case::ExpiredDeadlineReadsAsCapacity => expired_deadline_reads_as_capacity().await,
        Case::CancelledGateDropsProbe => cancelled_gate_drops_probe().await,
        Case::SemaphoreBoundsFanOut => semaphore_bounds_fan_out().await,
        Case::KnownFitAtBoundary => known_fit_at_boundary().await,
        Case::KnownFitJustPastBoundary => known_fit_just_past_boundary().await,
        Case::MixedGroupDisqualified => mixed_group_disqualified().await,
        Case::DeclarationOverridesMap => declaration_overrides_map().await,
        Case::DeclaresVisionSupport => declares_vision_support().await,
        Case::HealthWithoutDecision => health_without_decision().await,
        Case::UnknownDecidedTier => health_boundary_case(HealthBoundaryCase::UnknownTier).await,
        Case::EmptyCandidatePool => empty_candidate_pool().await,
        Case::EligibleFilterSkipsTextPeer => {
            health_boundary_case(HealthBoundaryCase::EligibleFilter).await
        }
        Case::HealthPlanFloorRejectsDefault => health_plan_floor_rejects_default().await,
        Case::PlanOffDefaultUsed => plan_off_default_used().await,
        Case::ProbeErrorMatrix => probe_error_matrix().await,
        Case::HealthStartAtDecidedTier => {
            health_boundary_case(HealthBoundaryCase::StartAtDecided).await
        }
        Case::ContextOnlyPeerFilter => health_boundary_case(HealthBoundaryCase::ContextOnly).await,
    }
}

async fn no_vision_candidate_exact() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["vision-low"])
        .tier("MEDIUM", &["text-mid"])
        .deployment("vision-low", Some(true))
        .deployment("text-mid", Some(false));
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text-mid")
        .decision(decision("text-mid", Some("MEDIUM"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let error = run.modality().await.unwrap_err();
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.error_type(), "BadRequestError");
    let expected = concat!(
        "Auto-router probe received a request with image input, but no model at or above ",
        "the decided tier accepts images and modality_routing is enabled. Tiers checked: ",
        "MEDIUM, COMPLEX, REASONING. Add a vision-capable model to a tier, or set a ",
        "vision-capable default_model, or remove the image content."
    );
    assert_eq!(error.to_string(), expected);
    match &error {
        GateError::NoVisionCandidate { model, tiers } => {
            assert_eq!(model, "probe");
            assert_eq!(tiers, "MEDIUM, COMPLEX, REASONING");
        }
        GateError::Pick(_)
        | GateError::Scoring(_)
        | GateError::PlanMode(_)
        | GateError::Tier(_)
        | GateError::Json { .. }
        | GateError::UnknownCause { .. } => panic!("the gate raised the wrong error"),
    }
    assert!(picker.calls().is_empty());
}

async fn unknown_cause() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["text"])
        .tier("MEDIUM", &["vision"])
        .deployment("text", Some(false))
        .deployment("vision", Some(true));
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("text")
        .decision(decision("text", Some("SIMPLE"), "made_up"))
        .resolved(vec![user_image()]);
    let error = run.modality().await.unwrap_err();
    assert!(matches!(error, GateError::UnknownCause { .. }));
    assert_eq!(error.status_code(), 500);
    assert_eq!(error.error_type(), "InternalServerError");
    assert!(error.to_string().contains("made_up"));
}

async fn picker_refused_continues_to_default() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["a", "b"])
        .default_model("backup")
        .deployment("a", None)
        .deployment("b", None)
        .deployment("backup", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Refused]);
    let answers = Answers::new(&[
        ("a", Answer::NoHealthy),
        ("b", Answer::Live),
        ("backup", Answer::Live),
    ]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("a")
        .decision(decision("a", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "backup");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_default_fallback")
    );
    let calls = picker.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].allowed, vec!["b"]);
    assert_eq!(
        answers
            .calls()
            .iter()
            .map(|call| call.group.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "backup"]
    );
}

async fn picker_draw_fails() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["a", "b"])
        .deployment("a", None)
        .deployment("b", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Draw]);
    let answers = Answers::new(&[("a", Answer::NoHealthy), ("b", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("a")
        .decision(decision("a", Some("SIMPLE"), "heuristic_scorer"));
    let error = run.health().await.unwrap_err();
    assert!(matches!(
        error,
        GateError::Pick(PickError::Placement(TierPlacementError::Draw))
    ));
    assert_eq!(error.status_code(), 500);
}

async fn placement_picker_delegates() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["a", "b"])
        .deployment("a", None)
        .deployment("b", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[]);
    let run = Run::new(&world, &picker, &answers, &vision);
    let allowed = vec!["a".to_owned(), "b".to_owned()];
    let chosen = run
        .pick(&Tier::BuiltIn(ComplexityTier::Simple), &allowed)
        .await
        .unwrap();
    assert_eq!(chosen, "a");
}

async fn expired_deadline_reads_as_capacity() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["slow", "other"])
        .deployment("slow", None)
        .deployment("other", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("other")]);
    let answers = Answers::new(&[("slow", Answer::Pending), ("other", Answer::Live)]);
    let deadline = Instant::now() - Duration::from_secs(1);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("slow")
        .decision(decision("slow", Some("SIMPLE"), "heuristic_scorer"))
        .deadline(deadline);
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "slow");
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("heuristic_scorer")
    );
    assert!(picker.calls().is_empty());
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "slow");
}

async fn cancelled_gate_drops_probe() {
    let mut world = World::new();
    world.tier("SIMPLE", &["slow"]).deployment("slow", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("slow", Answer::Pending)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("slow")
        .decision(decision("slow", Some("SIMPLE"), "heuristic_scorer"));
    runtime().block_on(async {
        let gate = run.health();
        tokio::pin!(gate);
        tokio::select! {
            _ = &mut gate => panic!("the gate completed after its caller cancelled"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    });
    assert!(answers.was_dropped());
}

async fn semaphore_bounds_fan_out() {
    let names: Vec<String> = (0..10_u32).map(|index| format!("group-{index}")).collect();
    let entries: Vec<(&str, Answer)> = names
        .iter()
        .map(|name| (name.as_str(), Answer::SlowLive))
        .collect();
    let answers = Answers::new(&entries);
    let groups: Vec<&str> = names.iter().map(String::as_str).collect();
    let request_kwargs = JsonMap::new();
    let batch = ProbeBatch {
        messages: None,
        input: None,
        request_kwargs: &request_kwargs,
        deadline: None,
    };
    let live = can_serve_all(&answers, &groups, &batch).await;
    assert!(live.into_iter().all(|live| live));
    assert_eq!(answers.max_active(), 8);
}

fn fit_world() -> World {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down"])
        .tier("MEDIUM", &["narrow"])
        .deployment("down", None)
        .deployment("narrow", None);
    world
}

fn fit_run<'run>(
    world: &'run World,
    picker: &'run ScriptedPicker,
    answers: &'run Answers,
    vision: &'run MapVision,
    window: u64,
) -> Run<'run> {
    Run::new(world, picker, answers, vision)
        .model("down")
        .decision(context_escalated(
            decision("down", Some("SIMPLE"), "heuristic_scorer"),
            "SIMPLE",
        ))
        .fit(fit(&[("narrow", Some(window), false)], 100))
}

async fn known_fit_at_boundary() {
    let world = fit_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("narrow")]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("narrow", Answer::Live)]);
    let mut run = fit_run(&world, &picker, &answers, &vision, 106);
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "narrow");
    assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("health_failover")
    );
}

async fn known_fit_just_past_boundary() {
    let world = fit_world();
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("narrow", Answer::Live)]);
    let mut run = fit_run(&world, &picker, &answers, &vision, 105);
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

async fn mixed_group_disqualified() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["mixed"])
        .tier("MEDIUM", &["vision"])
        .deployment("mixed", Some(true))
        .deployment_on("mixed", "text-only", Some(false))
        .deployment("vision", Some(true));
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("vision")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("mixed")
        .decision(decision("mixed", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision");
    assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
}

async fn declaration_overrides_map() {
    let mut world = World::new();
    world
        .modality()
        .tier("SIMPLE", &["declared-off"])
        .tier("MEDIUM", &["declared-on"])
        .deployment_on("declared-off", "declared-off", Some(false))
        .deployment_on("declared-on", "declared-on", Some(true));
    let vision = MapVision::new(&[
        ("declared-off", Verdict::Supported),
        ("declared-on", Verdict::Disabled),
    ]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("declared-on")]);
    let answers = Answers::new(&[]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("declared-off")
        .decision(decision("declared-off", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![user_image()]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "declared-on");
    assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
    let calls = picker.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].allowed, vec!["declared-on"]);
}

async fn declares_vision_support() {
    let mut world = World::new();
    world
        .deployment("declared", Some(true))
        .deployment_on("mixed", "declared", Some(true))
        .deployment_on("mixed", "other", Some(false))
        .deployment_on("fallback", "mapped", None)
        .deployment_on("fallback-empty", "", None);
    let vision = MapVision::new(&[
        ("mapped", Verdict::Supported),
        ("off", Verdict::Disabled),
        ("fallback-empty", Verdict::Supported),
    ]);
    assert!(model_declares_vision_support(
        &vision,
        &world.deployments,
        "declared"
    ));
    assert!(!model_declares_vision_support(
        &vision,
        &world.deployments,
        "mixed"
    ));
    assert!(model_declares_vision_support(
        &vision,
        &world.deployments,
        "mapped"
    ));
    assert!(!model_declares_vision_support(
        &vision,
        &world.deployments,
        "off"
    ));
    assert!(!model_declares_vision_support(
        &vision,
        &world.deployments,
        "unmapped"
    ));
    assert!(model_declares_vision_support(
        &vision,
        &world.deployments,
        "fallback"
    ));
    assert!(model_declares_vision_support(
        &vision,
        &world.deployments,
        "fallback-empty"
    ));
    assert_eq!(Verdict::from(Some(true)), Verdict::Supported);
    assert_eq!(Verdict::from(Some(false)), Verdict::Disabled);
    assert_eq!(Verdict::from(None), Verdict::Unknown);
}

async fn health_without_decision() {
    let mut world = World::new();
    world.tier("SIMPLE", &["a"]).deployment("a", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("a", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision).model("a");
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "a");
    assert!(response.routing_decision.is_none());
    assert!(answers.calls().is_empty());
}

#[derive(Clone, Copy)]
enum HealthBoundaryCase {
    UnknownTier,
    EligibleFilter,
    StartAtDecided,
    ContextOnly,
}

async fn health_boundary_case(case: HealthBoundaryCase) {
    match case {
        HealthBoundaryCase::UnknownTier => {
            let mut world = World::new();
            world.tier("SIMPLE", &["a"]).deployment("a", None);
            let vision = MapVision::new(&[]);
            let picker = ScriptedPicker::new(vec![]);
            let answers = Answers::new(&[("a", Answer::NoHealthy)]);
            let mut run = Run::new(&world, &picker, &answers, &vision)
                .model("a")
                .decision(decision("a", Some("CUSTOM"), "heuristic_scorer"));
            let response = run.health().await.unwrap();
            assert_eq!(response.model, "a");
            assert_eq!(
                decision_cause(&response).as_deref(),
                Some("heuristic_scorer")
            );
            let calls = answers.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].group, "a");
        }
        HealthBoundaryCase::EligibleFilter => {
            let mut world = World::new();
            world
                .modality()
                .tier("SIMPLE", &["down", "text"])
                .tier("MEDIUM", &["vision"])
                .deployment("down", Some(true))
                .deployment("text", Some(false))
                .deployment("vision", Some(true));
            let vision = MapVision::new(&[]);
            let picker = ScriptedPicker::new(vec![Scripted::Model("vision")]);
            let answers = Answers::new(&[
                ("down", Answer::NoHealthy),
                ("text", Answer::Live),
                ("vision", Answer::Live),
            ]);
            let mut run = Run::new(&world, &picker, &answers, &vision)
                .model("down")
                .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"))
                .resolved(vec![user_image()]);
            let response = run.health().await.unwrap();
            assert_eq!(response.model, "vision");
            assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
            assert_eq!(
                answers
                    .calls()
                    .iter()
                    .map(|call| call.group.as_str())
                    .collect::<Vec<_>>(),
                vec!["down", "vision"]
            );
        }
        HealthBoundaryCase::StartAtDecided => {
            let mut world = World::new();
            world
                .tier("SIMPLE", &["vision-simple"])
                .tier("MEDIUM", &["text-medium"])
                .tier("REASONING", &["vision-reasoning"])
                .deployment("vision-simple", None)
                .deployment("text-medium", None)
                .deployment("vision-reasoning", None);
            let vision = MapVision::new(&[]);
            let picker = ScriptedPicker::new(vec![Scripted::Model("vision-reasoning")]);
            let answers = Answers::new(&[("text-medium", Answer::NoHealthy)]);
            let mut run = Run::new(&world, &picker, &answers, &vision)
                .model("text-medium")
                .decision(context_escalated(
                    decision("text-medium", Some("MEDIUM"), "heuristic_scorer"),
                    "SIMPLE",
                ));
            let response = run.health().await.unwrap();
            assert_eq!(response.model, "vision-reasoning");
            assert_eq!(decision_tier(&response).as_deref(), Some("REASONING"));
            let calls = picker.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].tier, "REASONING");
        }
        HealthBoundaryCase::ContextOnly => {
            let mut world = World::new();
            world
                .modality()
                .tier("SIMPLE", &["down"])
                .tier("MEDIUM", &["medium-unknown"])
                .deployment("down", Some(true))
                .deployment("medium-unknown", Some(true));
            let vision = MapVision::new(&[]);
            let picker = ScriptedPicker::new(vec![Scripted::Model("medium-unknown")]);
            let answers = Answers::new(&[
                ("down", Answer::NoHealthy),
                ("medium-unknown", Answer::Live),
            ]);
            let mut run = Run::new(&world, &picker, &answers, &vision)
                .model("down")
                .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"))
                .resolved(vec![user_image()])
                .fit(fit(&[("medium-unknown", Some(106), true)], 100));
            let response = run.health().await.unwrap();
            assert_eq!(response.model, "medium-unknown");
            assert_eq!(decision_tier(&response).as_deref(), Some("MEDIUM"));
        }
    }
}

async fn empty_candidate_pool() {
    let mut world = World::new();
    world.tier("SIMPLE", &["solo"]).deployment("solo", None);
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("solo", Answer::NoHealthy)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("solo")
        .decision(decision("solo", Some("SIMPLE"), "heuristic_scorer"));
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "solo");
    assert!(picker.calls().is_empty());
    assert_eq!(answers.calls().len(), 1);
}

async fn health_plan_floor_rejects_default() {
    let mut world = World::new();
    world
        .tier("SIMPLE", &["down"])
        .tier("MEDIUM", &["mid"])
        .deployment("down", None)
        .deployment("mid", None)
        .deployment("backup", None)
        .default_model("backup");
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![]);
    let answers = Answers::new(&[("down", Answer::NoHealthy), ("backup", Answer::Live)]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("down")
        .decision(decision("down", Some("SIMPLE"), "heuristic_scorer"))
        .resolved(vec![system_text(
            "You are currently running in \"Plan\" mode.",
        )])
        .plan_floor("MEDIUM");
    let response = run.health().await.unwrap();
    assert_eq!(response.model, "down");
    assert!(picker.calls().is_empty());
    let calls = answers.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].group, "down");
}

async fn plan_off_default_used() {
    let mut world = World::new();
    world
        .modality()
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
        .resolved(vec![
            system_text("You are currently running in \"Plan\" mode."),
            user_image(),
        ]);
    let response = run.modality().await.unwrap();
    assert_eq!(response.model, "vision-default");
    assert!(decision_tier(&response).is_none());
    assert_eq!(
        decision_cause(&response).as_deref(),
        Some("modality_escalation")
    );
    assert!(picker.calls().is_empty());
}

async fn probe_error_matrix() {
    let entries = [
        (
            "marker-0",
            Answer::ValueError("Deployment over user-defined ratelimit."),
        ),
        (
            "marker-1",
            Answer::ValueError("Deployment has all max_parallel_requests slots in use."),
        ),
        (
            "marker-2",
            Answer::ValueError("No deployments available for selected model"),
        ),
        (
            "marker-3",
            Answer::ValueError("All deployments for selected model are in cooldown"),
        ),
        (
            "marker-4",
            Answer::ValueError("Not allowed to access model due to tags configuration"),
        ),
        (
            "marker-5",
            Answer::ValueError("No deployments available - crossed budget"),
        ),
        (
            "marker-6",
            Answer::ValueError("There are no healthy deployments for this model"),
        ),
        (
            "marker-7",
            Answer::ValueError(
                "Every deployment for it is a strategy router marker (auto_router/...), which is not a callable model, and no pre-routing strategy selected a deployment for this request",
            ),
        ),
        ("quiet", Answer::ValueError("something else went wrong")),
        ("no-healthy", Answer::NoHealthy),
        ("bad-request", Answer::BadRequest),
        ("window", Answer::ContextWindowExceeded),
        ("cooldown", Answer::RateLimited),
        ("over-limit", Answer::RateLimitedBasic),
    ];
    let answers = Answers::new(&entries);
    let groups: Vec<&str> = entries.iter().map(|(name, _)| *name).collect();
    let request_kwargs = JsonMap::new();
    let batch = ProbeBatch {
        messages: None,
        input: None,
        request_kwargs: &request_kwargs,
        deadline: None,
    };
    let live = can_serve_all(&answers, &groups, &batch).await;
    assert_eq!(
        live,
        [
            true, true, true, true, true, true, true, true, false, false, false, false, false,
            false
        ]
    );
}

#[test]
fn catalog_vision_reads_the_model_map() {
    let catalog = ModelCatalog::parse(
        r#"{"map-vision":{"supports_vision":true,"litellm_provider":"openai"},"map-text":{"supports_vision":false,"litellm_provider":"openai"},"map-quiet":{"litellm_provider":"openai"}}"#.as_bytes(),
        UnknownFields::Warn,
    )
    .unwrap();
    let vision = CatalogVision { catalog: &catalog };
    assert_eq!(vision.verdict("map-vision"), Verdict::Supported);
    assert_eq!(vision.verdict("map-text"), Verdict::Disabled);
    assert_eq!(vision.verdict("map-quiet"), Verdict::Unknown);
    assert_eq!(vision.verdict("map-missing"), Verdict::Unknown);
}
