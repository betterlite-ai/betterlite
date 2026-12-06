use betterlite_config::sections::complexity_sessions::{ClassificationMode, PluginsFlag};
use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::affinity_claims::error::AffinityError;
use crate::cache_cost_routing::PreRoutingResponse;

use super::super::error::{SessionCacheError, SessionError};
use super::support::{
    CannedClassify, Fault, MemoryCache, ScriptedRng, World, cache_key, classified, decision, json,
    litellm_request, metadata, pin, request, routing, runtime, session_request, text, user,
};

#[rstest]
#[case::ordinary("heuristic_scorer", &[], false, true)]
#[case::default_model_fallback("default_model_fallback", &[], false, false)]
#[case::plan_mode("plan_mode", &[], false, false)]
#[case::housekeeping("housekeeping", &[], false, false)]
#[case::modality_escalation("modality_escalation", &[], false, false)]
#[case::modality_pin_override("modality_pin_override", &[], false, false)]
#[case::health_failover("health_failover", &[], false, false)]
#[case::health_default_fallback("health_default_fallback", &[], false, false)]
#[case::circuit_open("heuristic_scorer", &["classifier-circuit-open"], false, false)]
#[case::other_signal("heuristic_scorer", &["context_escalation"], false, true)]
#[case::context_escalated("heuristic_scorer", &[], true, false)]
fn the_pin_gate_follows_the_decision_facts(
    #[case] cause: &str,
    #[case] signals: &[&str],
    #[case] context_escalated: bool,
    #[case] pinned: bool,
) {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(classified(
        "smart",
        Some("COMPLEX"),
        cause,
        signals,
        context_escalated,
    )));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    if pinned {
        assert_eq!(
            cache.last_write(),
            Some((key, pin("smart", Some("COMPLEX")), 3600))
        );
    } else {
        assert_eq!(cache.writes(), 0);
        assert_eq!(cache.stored(&key), None);
    }
}

#[rstest]
#[case::deployment_only(ClassificationMode::EveryRequest, false, true, false, Some(3600))]
#[case::session_affinity(ClassificationMode::EveryRequest, true, true, false, Some(3600))]
#[case::user_turn(ClassificationMode::UserTurn, false, false, false, Some(3600))]
#[case::pin_switches_off(ClassificationMode::EveryRequest, false, false, false, None)]
#[case::plugins(ClassificationMode::EveryRequest, true, true, true, None)]
fn the_session_marker_follows_the_pin_switches(
    #[case] mode: ClassificationMode,
    #[case] session_affinity: bool,
    #[case] deployment_affinity: bool,
    #[case] plugins: bool,
    #[case] ttl: Option<u32>,
) {
    let mut world = World::new();
    world.session.classification_mode = mode;
    world.session.session_affinity = session_affinity;
    world.session.deployment_affinity = deployment_affinity;
    world.session.plugins_configured = PluginsFlag(plugins);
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
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.session_affinity_ttl_seconds, ttl);
}

#[rstest]
#[case::null("null")]
#[case::boolean("true")]
#[case::number("1")]
#[case::short_list(r#"["a"]"#)]
#[case::three_list(r#"["a", "SIMPLE", "extra"]"#)]
#[case::empty_object("{}")]
#[case::model_not_text(r#"{"model": 7}"#)]
#[case::tier_not_text(r#"{"model": "cheap-a", "tier": 7}"#)]
#[case::unknown_tier(r#"{"model": "cheap-a", "tier": "GOLD"}"#)]
fn a_pin_of_the_wrong_shape_is_ignored(#[case] raw: &str) {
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
    cache.seed(&key, json(raw));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("smart", Some("COMPLEX")), 3600))
    );
}

#[rstest]
#[case::unscoped(None)]
#[case::metadata_hash(Some("caller-a"))]
fn the_caller_scope_namespaces_the_session_key(#[case] hash: Option<&str>) {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = match hash {
        Some(value) => request(&[
            ("session_id", text("s1")),
            ("user_api_key_hash", text(value)),
        ]),
        None => request(&[("session_id", text("s1"))]),
    };
    let scope = hash.unwrap_or("unscoped");
    let key = format!("complexity_router_session_affinity:v1:router:{scope}:s1");
    assert_eq!(cache_key("s1", &kwargs), key);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    assert_eq!(classifier.calls(), 0);
    assert_eq!(cache.reads(), vec![key]);
}

#[test]
fn litellm_metadata_scopes_the_session_key_before_metadata() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = litellm_request(&[
        ("session_id", text("s1")),
        ("user_api_key_hash", text("top")),
    ]);
    kwargs.insert(
        "metadata".to_owned(),
        Json::Object(metadata(&[("user_api_key_hash", text("bottom"))])),
    );
    let key = cache_key("s1", &kwargs);
    assert_eq!(key, "complexity_router_session_affinity:v1:router:top:s1");
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(classifier.calls(), 0);
}

#[rstest]
#[case::session_id_number("session_id", "7")]
#[case::session_id_boolean("session_id", "true")]
#[case::session_id_list("session_id", r#"["s"]"#)]
#[case::caller_hash_number("user_api_key_hash", "7")]
fn a_non_text_metadata_field_is_an_error(#[case] field: &str, #[case] raw: &str) {
    let expected = field;
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut pairs: Vec<(&str, Json)> = Vec::new();
    if field == "session_id" {
        pairs.push((field, json(raw)));
    } else {
        pairs.push(("session_id", text("s1")));
        pairs.push((field, json(raw)));
    }
    let mut kwargs = request(&pairs);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let error = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap_err();
    assert!(matches!(
        error,
        SessionError::Affinity(AffinityError::MetadataNotText { field: found }) if found == expected
    ));
    assert_eq!(classifier.calls(), 0);
    assert!(cache.reads().is_empty());
}

#[test]
fn a_generated_session_id_is_not_a_session() {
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
    let mut kwargs = request(&[
        ("session_id", text("s1")),
        ("litellm_session_id_generated", Json::Bool(true)),
    ]);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(classifier.calls(), 1);
    assert!(cache.reads().is_empty());
    assert_eq!(cache.writes(), 0);
}

#[test]
fn a_null_session_id_is_not_a_session() {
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
    let mut kwargs = request(&[("session_id", Json::Null)]);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(classifier.calls(), 1);
    assert!(cache.reads().is_empty());
}

#[test]
fn an_empty_session_id_is_still_a_session() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text(""))]);
    let key = cache_key("", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    assert_eq!(classifier.calls(), 0);
    assert_eq!(cache.reads(), vec![key]);
}

#[test]
fn a_missing_session_id_never_reads_the_caller_hash() {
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
    let mut kwargs = request(&[("user_api_key_hash", json("7"))]);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
}

#[test]
fn a_cancelled_session_write_propagates() {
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
    cache.fail(Fault::WriteCancelled);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let error = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap_err();
    assert!(matches!(
        error,
        SessionError::Cache(SessionCacheError::WriteCancelled)
    ));
    assert_eq!(cache.writes(), 0);
}

#[test]
fn a_bare_model_pin_takes_its_configured_tier() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, text("mid"));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "mid");
    assert_eq!(decision(&response).get("tier"), Some(&text("MEDIUM")));
    assert_eq!(
        cache.last_write(),
        Some((key, pin("mid", Some("MEDIUM")), 3600))
    );
}

#[test]
fn an_escalation_at_the_top_tier_keeps_the_pin() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    cache.seed(&cache_key("s1", &kwargs), pin("brain", Some("REASONING")));
    let messages = [user("LITELLM ESCALATE")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "brain");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_pin"))
    );
    assert_eq!(
        decision(&response).get("escalated"),
        Some(&Json::Bool(false))
    );
    assert_eq!(
        decision(&response).get("escalation_keyword"),
        Some(&text("LITELLM ESCALATE"))
    );
    assert_eq!(random.draws(), 0);
}

#[test]
fn an_escalation_off_the_tier_ladder_reclassifies() {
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
    cache.seed(&key, pin("ghost", None));
    let messages = [user("LITELLM ESCALATE")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("smart", Some("COMPLEX")), 3600))
    );
}

#[test]
fn the_refresh_write_carries_the_configured_ttl() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.session.session_affinity_ttl_seconds = 1;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.session_affinity_ttl_seconds, Some(1));
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 1))
    );
}

#[test]
fn a_classified_response_without_a_decision_is_pinned() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(Some(PreRoutingResponse {
        model: "smart".to_owned(),
        messages: None,
        routing_decision: None,
        session_affinity_ttl_seconds: None,
        litellm_params: None,
    }));
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(cache.last_write(), Some((key, pin("smart", None), 3600)));
}

#[test]
fn a_plan_sentinel_blocks_the_pin_write() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.turn.plan_mode_min_tier = Some("COMPLEX".to_owned());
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
    let messages = [user("Plan mode is active. Read only.")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "smart");
    assert_eq!(classifier.calls(), 1);
    assert_eq!(cache.writes(), 0);
}

// a built-in tier name is active even when no pool is configured for it
#[test]
fn a_pin_on_an_active_tier_without_a_pool_still_replays() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.tiers.pools.remove("MEDIUM");
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("mid", Some("MEDIUM")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "mid");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_pin"))
    );
    assert_eq!(
        cache.last_write(),
        Some((key, pin("mid", Some("MEDIUM")), 3600))
    );
}
