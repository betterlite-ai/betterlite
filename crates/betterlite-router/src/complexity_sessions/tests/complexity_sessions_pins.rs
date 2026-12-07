use async_trait::async_trait;
use betterlite_config::sections::complexity_sessions::ClassificationMode;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::{Content, Message};
use indexmap::IndexMap;
use serde_json::Number;

use crate::adaptive_classification::constants::CHOSEN_MODEL_KEY;
use crate::affinity_claims::pin::{AffinityPin, StoredPin};
use crate::cache_cost_routing::PreRoutingResponse;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::complexity_placement::TierPlacement;
use crate::complexity_placement::pin::tier_pin_cache_key;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::context_placement::ContextPlacement;
use crate::context_placement::error::PlacementError;
use crate::context_placement::request::{OutOfBand, RequestCounter};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_predicates::JsonMap;
use crate::tier_definitions::model::TierDefinition;

use super::super::pins::parse_session_affinity_pin;
use super::super::ports::SessionRequest;
use super::support::{
    CannedClassify, LAST_SAMPLE, MemoryCache, ScriptedRng, World, ZERO, cache_key, classified,
    decision, json, litellm_request, pin, pool, request, routing, runtime, session_request, single,
    text, user,
};

struct BigCounter;

#[async_trait]
impl RequestCounter for BigCounter {
    async fn count(&self, _messages: &[ChatMessage], _text: &str) -> Result<u64, PlacementError> {
        Ok(2000)
    }
}

fn raw_message(content: &str) -> Message {
    Message {
        role: "user".to_owned(),
        content: Some(Content::Text(content.to_owned())),
        name: None,
        provider_specific_fields: IndexMap::new(),
    }
}

fn raw_session_request<'request>(
    request_kwargs: &'request mut JsonMap,
    raw: &'request [Message],
    resolved: &'request [ChatMessage],
) -> SessionRequest<'request> {
    SessionRequest {
        model: "complexity",
        request_kwargs,
        messages: Some(raw),
        resolved: Some(resolved),
        input: None,
        specific_deployment: false,
        out_of_band: OutOfBand::default(),
        compaction_pending: false,
    }
}

fn windowed_deployment(model: &str, window: u64) -> DeploymentSpec {
    let mut model_info = IndexMap::new();
    model_info.insert(
        "max_input_tokens".to_owned(),
        Json::Number(Number::from(window)),
    );
    DeploymentSpec {
        model_name: model.to_owned(),
        litellm_params: IndexMap::new(),
        model_info,
        extra: IndexMap::new(),
    }
}

fn window_world() -> World {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.context_config.enabled = true;
    let mut catalog = DeploymentCatalog::default();
    catalog.push(windowed_deployment("cheap-a", 1_u64));
    catalog.push(windowed_deployment("smart", 100_000_u64));
    world.catalog = catalog;
    world
}

fn context_escalated_replay(
    world: &World,
    counter: &BigCounter,
) -> (PreRoutingResponse, MemoryCache, String) {
    let context = ContextPlacement {
        config: &world.context_config,
        deployments: &world.catalog,
        model_info: &world.model_info,
        counter,
    };
    let placement = TierPlacement {
        config: &world.placement_config,
        tiers: &world.tiers,
        default_model: world.default_model.as_deref(),
        context: &context,
        claims: &world.claims,
        model_name: &world.model_name,
        tier_affinity_config: &world.affinity_config,
        deployment_pin: world.session.uses_deployment_pin(),
        session_affinity_ttl_seconds: world.session.session_affinity_ttl_seconds,
    };
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let resolved = [user("hello")];
    let raw = vec![raw_message("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(
            raw_session_request(&mut kwargs, &raw, &resolved),
            &mut random,
        ))
        .unwrap()
        .unwrap();
    (response, cache, key)
}

fn seed_tier_claim(
    world: &World,
    placement: &TierPlacement<'_>,
    tier: ComplexityTier,
    session_id: &str,
    model: &str,
) {
    let key = tier_pin_cache_key(placement, &Tier::BuiltIn(tier), session_id, None, None).unwrap();
    let claimed = AffinityPin(IndexMap::from([("model".to_owned(), model.to_owned())]));
    world
        .claims
        .local
        .set(&key, &StoredPin::Pin(claimed), 3600)
        .unwrap();
}

#[test]
fn a_two_element_list_pin_replays_its_model_and_tier() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, json(r#"["cheap-a", "SIMPLE"]"#));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    assert_eq!(decision(&response).get("tier"), Some(&text("SIMPLE")));
    assert_eq!(classifier.calls(), 0);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 3600))
    );
}

#[test]
fn a_bare_pin_takes_the_most_severe_tier_that_lists_its_model() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("SIMPLE".to_owned(), pool(&["cheap-a", "mid"]));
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
        decision(&response).get("cause"),
        Some(&text("session_affinity_pin"))
    );
    assert_eq!(
        cache.last_write(),
        Some((key, pin("mid", Some("MEDIUM")), 3600))
    );
}

#[test]
fn a_bare_pin_outside_the_middle_tiers_takes_the_more_severe_one() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("REASONING".to_owned(), pool(&["brain", "mid"]));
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
    assert_eq!(decision(&response).get("tier"), Some(&text("REASONING")));
    assert_eq!(
        cache.last_write(),
        Some((key, pin("mid", Some("REASONING")), 3600))
    );
}

#[test]
fn a_custom_tier_label_rides_along_with_the_replay() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .labels
        .insert(ComplexityTier::Simple, "Budget".to_owned());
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
    assert_eq!(response.model, "cheap-a");
    assert_eq!(decision(&response).get("tier"), Some(&text("SIMPLE")));
    assert_eq!(decision(&response).get("tier_label"), Some(&text("Budget")));
}

#[test]
fn a_custom_tier_pin_replays_its_model_without_a_label() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world.tiers.definitions = Some(vec![TierDefinition {
        name: "GOLD".to_owned(),
        description: None,
    }]);
    world
        .tiers
        .pools
        .insert("GOLD".to_owned(), single("gold-model"));
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("gold-model", Some("GOLD")));
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "gold-model");
    assert_eq!(decision(&response).get("tier"), Some(&text("GOLD")));
    assert!(decision(&response).get("tier_label").is_none());
    assert_eq!(classifier.calls(), 0);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("gold-model", Some("GOLD")), 3600))
    );
}

#[test]
fn a_top_tier_escalation_replays_its_pinned_model() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("REASONING".to_owned(), pool(&["brain-a", "brain-b"]));
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("brain-a", Some("REASONING")));
    let messages = [user("LITELLM ESCALATE")];
    let mut random = ScriptedRng::new(&[LAST_SAMPLE]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "brain-a");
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
    assert_eq!(
        cache.last_write(),
        Some((key, pin("brain-a", Some("REASONING")), 3600))
    );
}

#[test]
fn an_escalation_onto_the_pinned_model_still_counts_as_escalated() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("COMPLEX".to_owned(), pool(&["mid", "smart"]));
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("mid", Some("MEDIUM")));
    let messages = [user("LITELLM ESCALATE")];
    let mut random = ScriptedRng::new(&[ZERO]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "mid");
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
        Some((key, pin("mid", Some("COMPLEX")), 3600))
    );
}

#[test]
fn a_codex_reminder_only_turn_replays_under_user_turn() {
    let mut world = World::new();
    world.session.classification_mode = ClassificationMode::UserTurn;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[
        ("session_id", text("s1")),
        ("user_agent", text("codex-cli/0.2")),
    ]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("<environment_context>workspace</environment_context>")];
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
    assert_eq!(cache.reads(), vec![key.clone()]);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 3600))
    );
}

#[test]
fn a_codex_marker_without_a_codex_client_reclassifies() {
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
    let messages = [user("<environment_context>workspace</environment_context>")];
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
fn an_adaptive_replay_fills_in_missing_metadata() {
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
    let mut kwargs = litellm_request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("again")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    let chosen = match kwargs.get("metadata") {
        Some(Json::Object(fields)) => fields.get(CHOSEN_MODEL_KEY).cloned(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    assert_eq!(chosen, Some(text("cheap-a")));
}

#[test]
fn a_replay_echoes_the_original_messages() {
    let mut world = World::new();
    world.session.session_affinity = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let resolved = [user("hello")];
    let raw = vec![raw_message("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(
            raw_session_request(&mut kwargs, &raw, &resolved),
            &mut random,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "cheap-a");
    assert_eq!(response.messages, Some(raw));
}

#[test]
fn a_context_escalated_replay_moves_the_tier_but_keeps_the_pin() {
    let world = window_world();
    let counter = BigCounter;
    let (response, cache, key) = context_escalated_replay(&world, &counter);
    assert_eq!(response.model, "smart");
    assert_eq!(decision(&response).get("tier"), Some(&text("COMPLEX")));
    assert_eq!(
        decision(&response).get("context_escalated"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        decision(&response).get("context_escalation_original_tier"),
        Some(&text("SIMPLE"))
    );
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_pin"))
    );
    assert_eq!(response.messages, Some(vec![raw_message("hello")]));
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 3600))
    );
}

#[test]
fn a_tier_claim_does_not_override_a_replayed_pin_model() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("SIMPLE".to_owned(), pool(&["cheap-a", "mid-b"]));
    let context = world.context();
    let placement = world.placement(&context);
    seed_tier_claim(&world, &placement, ComplexityTier::Simple, "s1", "mid-b");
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
    assert_eq!(response.model, "cheap-a");
    assert_eq!(
        cache.last_write(),
        Some((key, pin("cheap-a", Some("SIMPLE")), 3600))
    );
}

#[test]
fn an_escalated_replay_keeps_the_tier_claims_winning_model() {
    let mut world = World::new();
    world.session.session_affinity = true;
    world
        .tiers
        .pools
        .insert("MEDIUM".to_owned(), pool(&["mid-a", "mid-b"]));
    let context = world.context();
    let placement = world.placement(&context);
    seed_tier_claim(&world, &placement, ComplexityTier::Medium, "s1", "mid-b");
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = request(&[("session_id", text("s1"))]);
    let key = cache_key("s1", &kwargs);
    cache.seed(&key, pin("cheap-a", Some("SIMPLE")));
    let messages = [user("LITELLM ESCALATE")];
    let mut random = ScriptedRng::new(&[ZERO]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap()
        .unwrap();
    assert_eq!(response.model, "mid-b");
    assert_eq!(
        decision(&response).get("cause"),
        Some(&text("session_affinity_escalation"))
    );
    assert_eq!(
        decision(&response).get("escalated"),
        Some(&Json::Bool(true))
    );
    assert_eq!(random.draws(), 1);
    assert_eq!(
        cache.last_write(),
        Some((key, pin("mid-b", Some("MEDIUM")), 3600))
    );
}

#[test]
fn a_raw_model_name_request_marks_its_metadata() {
    let mut world = World::new();
    world.placement_config.return_raw_model_name = true;
    let context = world.context();
    let placement = world.placement(&context);
    let cache = MemoryCache::new();
    let classifier = CannedClassify::new(None);
    let service = routing(&placement, &world, &cache, &classifier);
    let mut kwargs = litellm_request(&[("session_id", text("s1"))]);
    let messages = [user("hello")];
    let mut random = ScriptedRng::new(&[]);
    let response = runtime()
        .block_on(service.pre_route(session_request(&mut kwargs, Some(&messages)), &mut random))
        .unwrap();
    assert!(response.is_none());
    let marked = match kwargs.get("litellm_metadata") {
        Some(Json::Object(fields)) => fields
            .get("_complexity_router_return_raw_model_name")
            .cloned(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    assert_eq!(marked, Some(Json::Bool(true)));
}

#[test]
fn a_pin_retains_its_model_and_tier_for_the_replay_draw() {
    let parsed =
        parse_session_affinity_pin(&pin("cheap-a", Some("SIMPLE")), &["SIMPLE", "MEDIUM"]).unwrap();
    let retained = parsed.retained();
    assert_eq!(retained.model, "cheap-a");
    assert_eq!(retained.tier.as_deref(), Some("SIMPLE"));
}
