use betterlite_config::sections::complexity_sessions::{ClassificationMode, PluginsFlag};
use betterlite_models::decisions::Json;

use crate::adaptive_classification::constants::CHOSEN_MODEL_KEY;

use super::super::error::{SessionCacheError, SessionError};
use super::support::{
    CannedClassify, Fault, LAST_SAMPLE, MemoryCache, ScriptedRng, World, ZERO, assistant,
    cache_key, classified, decision, pin, pool, request, routing, runtime, session_request, text,
    user,
};

#[test]
fn a_held_pin_replays_without_classifying() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "smart",
        Some("COMPLEX"),
        "heuristic_scorer",
        &[],
        false,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello again")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_pin"))
    );
    assert_eq!(decision(&response).get("tier"), Some(&text("SIMPLE")));
    assert_eq!(response.session_affinity_ttl_seconds, Some(3600));
    assert_eq!(classifier.calls(), 0);
    assert_eq!(cache.reads(), vec![key.clone()]);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 3600))
    );
    assert_eq!(cache.writes(), 1);
}

#[test]
fn a_user_turn_reclassifies_a_new_human_ask() {
    let mut world = World::new();
    world.session.classification_mode = ClassificationMode::UserTurn;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "smart",
        Some("COMPLEX"),
        "heuristic_scorer",
        &[],
        false,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("a brand new ask")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
    assert!(cache.reads().is_empty());
    assert_eq!(
        cache.last_write(),
        Some((key, pin("smart", Some("COMPLEX")), 3600))
    );
}

#[test]
fn a_user_turn_continuation_replays_the_held_pin() {
    let mut world = World::new();
    world.session.classification_mode = ClassificationMode::UserTurn;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("run the tests"), assistant("running")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("user_turn_continuation"))
    );
    assert_eq!(classifier.calls(), 0);
    assert_eq!(cache.writes(), 1);
}

#[test]
fn a_plan_floor_routes_up_without_rewriting_the_pin() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.turn.plan_mode_min_tier = Some("COMPLEX".to_owned());
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("Plan mode is active. Read only.")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(decision(&response).get("cause"), Some(&text("plan_mode")));
    assert_eq!(decision(&response).get("tier"), Some(&text("COMPLEX")));
    assert_eq!(
        decision(&response).get("matched_keyword"),
        Some(&text("Plan mode is active"))
    );
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 3600))
    );
    assert_eq!(cache.writes(), 1);
}

#[test]
fn an_escalation_re_pins_the_session_higher() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("MEDIUM".to_owned(), pool(&["mid-a", "mid-b"]));
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("please LITELLM ESCALATE this")];
    let mut random = ScriptedRng::new(&[ZERO]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "mid-a");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_escalation"))
    );
    assert_eq!(
        decision(&response).get("escalated"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        decision(&response).get("escalation_keyword"),
        Some(&text("LITELLM ESCALATE"))
    );
    assert_eq!(
        cache.last_write(),
        Some((key, pin("mid-a", Some("MEDIUM")), 3600))
    );
    assert_eq!(random.draws(), 1);
}

#[test]
fn a_foreign_caller_does_not_see_the_pin() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "cheap-a",
        Some("SIMPLE"),
        "heuristic_scorer",
        &[],
        false,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[
        ("session_id", text("s1")),
        ("user_api_key_hash", text("caller-b")),
    ]);
    let scoped = cache_key("s1", &kwargs);
    let unscoped = cache_key("s1", &request(&[("session_id", text("s1"))]));
    cache.seed(&unscoped, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(classifier.calls(), 1);
    assert_eq!(cache.reads(), vec![scoped]);
    assert_eq!(response.model, "cheap-a");
}

#[test]
fn a_plugin_pipeline_disables_the_session_pin() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.session.plugins_configured = PluginsFlag(true);
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "smart",
        Some("COMPLEX"),
        "heuristic_scorer",
        &[],
        false,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    cache.seed(&cache_key("s1", &kwargs), pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
    assert!(cache.reads().is_empty());
    assert_eq!(cache.writes(), 0);
    assert_eq!(response.session_affinity_ttl_seconds, None);
}

#[test]
fn a_backend_read_failure_classifies_again() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "smart",
        Some("COMPLEX"),
        "heuristic_scorer",
        &[],
        false,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    cache.seed(&cache_key("s1", &kwargs), pin("cheap-a", Some("SIMPLE")));
    cache.fail(Fault::Backend);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
    assert_eq!(cache.writes(), 0);
}

#[test]
fn a_backend_write_failure_keeps_the_classified_response() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "smart",
        Some("COMPLEX"),
        "heuristic_scorer",
        &[],
        false,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.fail(Fault::Backend);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(cache.stored(&key), None);
    assert_eq!(cache.writes(), 0);
}

#[test]
fn a_cancelled_session_read_propagates() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    cache.fail(Fault::ReadCancelled);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let error = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap_err();
    assert!(matches!(
        error,
        SessionError::Cache(SessionCacheError::ReadCancelled)
    ));
    assert_eq!(classifier.calls(), 0);
}

#[test]
fn an_adaptive_router_records_the_replayed_model() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = {
        let mut service = routing(&placement, &world, &cache, &classifier);
        service.adaptive = true;
        service
    };
    let mut kwargs = request(&[("session_id", text("s1"))]);
    cache.seed(&cache_key("s1", &kwargs), pin("cheap-a", Some("SIMPLE")));
    let messages = [user("again")];
    let mut random = ScriptedRng::new(&[]);
    runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    let chosen = match kwargs.get("metadata") {
        Some(Json::Object(metadata)) => metadata.get(CHOSEN_MODEL_KEY).cloned(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    assert_eq!(chosen, Some(text("cheap-a")));
}

#[test]
fn a_pin_on_an_unknown_model_replays_it_without_a_tier() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("ghost", None));
    let messages = [user("again")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "ghost");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_pin"))
    );
    assert!(decision(&response).get("tier").is_none());
    assert_eq!(cache.last_write(), Some((key, pin("ghost", None), 3600)));
}

#[test]
fn a_second_pool_sample_replays_the_other_end() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("MEDIUM".to_owned(), pool(&["mid-a", "mid-b"]));
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    cache.seed(&cache_key("s1", &kwargs), pin("cheap-a", Some("SIMPLE")));
    let messages = [user("LITELLM ESCALATE")];
    let mut random = ScriptedRng::new(&[LAST_SAMPLE]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "mid-b");
    assert_eq!(random.draws(), 1);
}
