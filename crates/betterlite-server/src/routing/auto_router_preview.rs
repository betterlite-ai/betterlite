pub mod error;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::complexity_turn_overrides::KeywordMatching;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::complexity::{
    ComplexityCall, ComplexityPorts, decide,
};
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::complexity_pipeline::Observations;
use betterlite_router::complexity_pipeline::turn::Semantic;
use betterlite_router::complexity_placement_gates::vision::CatalogVision;
use betterlite_router::complexity_sessions::ports::SessionRequest;
use betterlite_router::complexity_turn_overrides::semantic::SemanticKeywordIndex;
use betterlite_router::context_placement::facts::CatalogModelInfo;
use betterlite_router::context_placement::request::OutOfBand;
use betterlite_router::semantic_router::service::CallerContext;
use betterlite_router::strategy_registration::Ports;
use betterlite_router::strategy_registration::complexity::{ComplexityStrategy, build};
use betterlite_router::strategy_registration::declarations::{Marker, declarations};
use betterlite_router::strategy_registration::registry::StrategyKey;
use betterlite_router_ports::proxy_router::pre_call_inputs::RouterTokenCounter;
use betterlite_server_inference::auto_router_preview::RoutingTest;
use indexmap::IndexMap;
use rand::make_rng;
use rand::rngs::StdRng;
use serde::Serialize;

use self::error::PreviewRouteError;
use crate::app::inference::router_calls::route_embedder::RouterRouteEmbedder;
use crate::app::inference::router_completion::routing_ports;
use crate::routing::deployment_affinity::router_inputs;
use crate::state::ServerState;

const COMPLEXITY_ROUTER: &str = "auto_router/complexity_router";

// the one model_list entry the preview's config document declares
#[derive(Serialize)]
struct Document<'test> {
    model_list: [Entry<'test>; 1],
}

#[derive(Serialize)]
struct Entry<'test> {
    model_name: &'test str,
    litellm_params: Params<'test>,
}

#[derive(Serialize)]
struct Params<'test> {
    model: &'static str,
    complexity_router_config: &'test JsonObject,
    #[serde(
        rename = "complexity_router_default_model",
        skip_serializing_if = "Option::is_none"
    )]
    default_model: Option<&'test str>,
}

// the turn a preview classifies: the resolved body, its messages and the request kwargs the hook enriches
pub(crate) struct PreviewCall<'call> {
    pub(crate) test: &'call RoutingTest,
    pub(crate) messages: &'call [Message],
    pub(crate) request_kwargs: &'call mut JsonObject,
}

// ComplexityRouter(...).async_pre_routing_hook over the live router's ports; the main model is never called
pub(crate) async fn route(
    state: &Arc<ServerState>,
    call: PreviewCall<'_>,
) -> Result<Option<PreRoutingResponse>, PreviewRouteError> {
    let live = state
        .shared
        .strategies
        .get()
        .ok_or(PreviewRouteError::NoStrategies)?;
    let registered = &live.registration.ports;
    let strategy = Box::pin(strategy(state, call.test, registered)).await?;
    let router = state
        .shared
        .router
        .get()
        .ok_or(PreviewRouteError::NoRouter)?;
    let selection = routing_ports(state)?;
    let claims = router_inputs(&state.config)
        .ok_or(PreviewRouteError::Claims)?
        .claims;
    let semantic = semantic_index(&strategy, &registered.embedder)?;
    let catalog = state.shared.bundled_catalog.as_ref();
    let ports = ComplexityPorts {
        deployments: &router.catalog_snapshot(),
        model_info: &CatalogModelInfo { catalog },
        counter: &RouterTokenCounter {
            counter: selection.counter,
        },
        vision: &CatalogVision { catalog },
        eligibility: &selection.routing,
        claims: &claims,
        pins: state.shared.cache.as_ref(),
        semantic: semantic.as_ref().map(|index| -> &dyn Semantic { index }),
        cache_cost: None,
        savings_baseline: None,
    };
    Box::pin(classify(&strategy, &ports, call)).await
}

// ComplexityRouter.__init__ over the live strategy ports, registered nowhere; a body carries no plugins
async fn strategy(
    state: &ServerState,
    test: &RoutingTest,
    ports: &Ports<RouterRouteEmbedder>,
) -> Result<ComplexityStrategy, PreviewRouteError> {
    let config = Box::pin(loaded(state, test)).await?;
    let cache_aware = config.sections.cache_cost_routing.deployments.first();
    if cache_aware
        .and_then(Option::as_ref)
        .is_some_and(|row| row.enabled)
    {
        return Err(PreviewRouteError::CacheAware);
    }
    let declared = declarations(&config)?;
    let Some(Marker::Complexity(complexity)) = declared.markers.first().map(|row| &row.marker)
    else {
        return Err(PreviewRouteError::NoMarker);
    };
    let key = StrategyKey {
        model_name: test.router_name.clone(),
        tags: Vec::new(),
    };
    let mut built = build(ports, &key, complexity, &declared.facts)?;
    // a saved router's own plugins are keyed by its name, and RequestComplexityRouterConfig closes plugins off
    built.plugins = None;
    Ok(built)
}

// the body's config as one model_list entry, read by the loader every configured router goes through
async fn loaded(state: &ServerState, test: &RoutingTest) -> Result<Config, PreviewRouteError> {
    let document = Document {
        model_list: [Entry {
            model_name: &test.router_name,
            litellm_params: Params {
                model: COMPLEXITY_ROUTER,
                complexity_router_config: &test.complexity_router_config,
                default_model: test.default_model.as_deref(),
            },
        }],
    };
    let source = serde_json::to_string(&document)?;
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let loading = state
        .shared
        .client
        .tracker
        .spawn_blocking(move || loader.load(&source));
    Ok(loading.await??)
}

// the semantic keyword index ComplexityRouter builds when keyword matching is semantic
fn semantic_index(
    strategy: &ComplexityStrategy,
    embedder: &Arc<RouterRouteEmbedder>,
) -> Result<Option<SemanticKeywordIndex<RouterRouteEmbedder>>, PreviewRouteError> {
    if strategy.turns.keyword_matching != KeywordMatching::Semantic {
        return Ok(None);
    }
    let index = SemanticKeywordIndex::new(
        &strategy.turns,
        &strategy.resolved.tiers,
        Arc::clone(embedder),
    )?;
    Ok(Some(index))
}

async fn classify(
    strategy: &ComplexityStrategy,
    ports: &ComplexityPorts<'_>,
    call: PreviewCall<'_>,
) -> Result<Option<PreRoutingResponse>, PreviewRouteError> {
    let observations = Observations {
        caller: caller(call.request_kwargs),
        compaction: None,
        translations: None,
        encrypted_task: None,
        deadline: None,
    };
    // the hook reads system and tools beside the messages, and the raw body's tools for the plan-mode scan
    let system = call.request_kwargs.get("system").cloned();
    let tools = call.request_kwargs.get("tools").cloned();
    let request = SessionRequest {
        model: &call.test.router_name,
        request_kwargs: call.request_kwargs,
        messages: Some(call.messages),
        resolved: None,
        input: None,
        specific_deployment: false,
        out_of_band: OutOfBand {
            instructions: None,
            system: system.as_ref(),
            body_tools: tools.as_ref(),
            request_tools: tools.as_ref(),
        },
        compaction_pending: false,
    };
    let mut random = make_rng::<StdRng>();
    let routed = ComplexityCall {
        request,
        observations: &observations,
        random: &mut random,
    };
    let decision = Box::pin(decide(strategy, ports, routed)).await?;
    Ok(decision.map(|found| found.response))
}

// the request's metadata rides on the classifier and embedding calls, so they bill the calling key
fn caller(request_kwargs: &JsonObject) -> CallerContext {
    let metadata = match request_kwargs.get("metadata") {
        Some(Json::Object(fields)) => fields.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => IndexMap::new(),
    };
    CallerContext {
        metadata,
        litellm_metadata: IndexMap::new(),
        turn_off_message_logging: None,
        litellm_session_id: None,
        litellm_trace_id: None,
    }
}
