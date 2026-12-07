use betterlite_models::decisions::Json;

use super::support::{
    Answer, Answers, MapVision, Run, Scripted, ScriptedPicker, World, context_escalated, decision,
    decision_cause, decision_signals, decision_tier, fit, kwargs, metadata_chosen, user_image,
    world_with,
};

fn recovery_world() -> World {
    world_with(
        &[("SIMPLE", &["small", "other"])],
        &[("small", Some(false)), ("other", Some(true))],
    )
}

pub(super) async fn same_tier_health_recovery() {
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

pub(super) async fn health_default_fallback() {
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

pub(super) async fn context_upward_known_fit_only() {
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

pub(super) async fn health_probe_keeps_retry_bookkeeping() {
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

fn indexmap_object(session: &str) -> indexmap::IndexMap<String, Json> {
    let mut metadata = indexmap::IndexMap::new();
    metadata.insert("session_id".to_owned(), Json::Text(session.to_owned()));
    metadata
}

pub(super) async fn unknown_fault_reads_live() {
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

pub(super) async fn native_input_health_recovery() {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FallbackCase {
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

pub(super) async fn fallback(case: FallbackCase) {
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

pub(super) async fn health_peer_needs_vision() {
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

pub(super) async fn health_stays_in_decided_tier() {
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

pub(super) async fn health_skips_unfit_peer() {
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

pub(super) async fn health_unfit_pool_widens_window() {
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

pub(super) async fn health_does_not_reprobe_routed_model() {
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

pub(super) async fn health_modality_off_ignores_image() {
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

pub(super) async fn empty_default_model_not_used() {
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
