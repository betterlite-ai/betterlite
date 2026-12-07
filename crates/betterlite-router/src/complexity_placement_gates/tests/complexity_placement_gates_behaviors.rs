use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{
    Answer, Answers, MapVision, Run, Scripted, ScriptedPicker, World, decision, decision_cause,
    decision_signals, decision_tier, kwargs, metadata_chosen, runtime, system_text, user_image,
};
use crate::complexity_placement_gates::error::GateError;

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
        Case::UnknownProbeFailureStillFinalChecks => {
            unknown_probe_failure_still_final_checks().await
        }
        Case::NativeInputHealthRecovery => native_input_health_recovery().await,
        Case::ModalityGatesOff => modality_gates_off().await,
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
) -> crate::cache_cost_routing::PreRoutingResponse {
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
    let moved = vec!["modality:image", "modality_escalated_from:MEDIUM"];
    assert_eq!(decision_signals(&response), moved);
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

async fn context_upward_known_fit_only() {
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
    let vision = MapVision::new(&[]);
    let picker = ScriptedPicker::new(vec![Scripted::Model("medium-fits")]);
    let answers = Answers::new(&[
        ("simple-a", Answer::NoHealthy),
        ("medium-fits", Answer::Live),
    ]);
    let mut run = Run::new(&world, &picker, &answers, &vision)
        .model("simple-a")
        .decision(super::support::context_escalated(
            decision("simple-a", Some("SIMPLE"), "heuristic_scorer"),
            "SIMPLE",
        ))
        .fit(super::support::fit(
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

async fn unknown_probe_failure_still_final_checks() {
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
