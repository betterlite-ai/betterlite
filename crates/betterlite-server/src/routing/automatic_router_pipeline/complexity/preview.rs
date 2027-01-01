use super::{
    Arc, ComplexityStrategy, DeploymentSpec, Derived, HookCall, Json, JsonMap, PreRoutingResponse,
    Semantic, ServerHook, route, transcode,
};
use crate::{
    app::inference::router_calls::route_embedder::RouterRouteEmbedder,
    routing::strategy_registration::{LiveStrategies, catalog::catalog_config},
};
use arc_swap::ArcSwap;
use betterlite_config::sections::complexity_turn_overrides::KeywordMatching;
use betterlite_prompts::message_content::Message;
use betterlite_router::{
    complexity_turn_overrides::semantic::SemanticKeywordIndex,
    pre_routing_registry::Request as HookRequest,
    strategy_registration::{
        Ports, StrategyRegistration,
        declarations::{Declarations, Marker, declarations},
        error::RegistrationError,
        registry::Registries,
    },
};
use betterlite_server_inference::auto_router_preview::{Request, decision::DecisionError};
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, text};
use rand::{make_rng, rngs::StdRng};
use std::{collections::BTreeMap, sync::Mutex};

type Snapshot = Arc<Registries<RouterRouteEmbedder>>;

fn declared(
    live: &LiveStrategies,
    marker: &mut DeploymentSpec,
    default_model: Option<String>,
) -> Result<Declarations, DecisionError> {
    // These constructor inputs have no config section. Keep them out of the config loader.
    let Some(Json::Object(fields)) = marker.litellm_params.get_mut(CONFIG_FIELD) else {
        return Err(DecisionError::Setup);
    };
    let mut take = |key: &str| text(fields.shift_remove(key).as_ref()).map(str::to_owned);
    let fallback = take("default_model");
    let tier = take("fallback_tier");
    let prompt = take("classification_prompt");
    let examples = take("classification_examples");
    let config = catalog_config([&*marker])
        .inspect_err(|error| tracing::warn!(%error,"preview configuration rejected"))
        .map_err(|_error| DecisionError::Setup)?;
    let mut result = declarations(&config).map_err(Box::new)?;
    let deployment = result
        .markers
        .first_mut()
        .ok_or(DecisionError::NoDecision)?;
    let Marker::Complexity(settings) = &mut deployment.marker else {
        return Err(DecisionError::NoDecision);
    };
    settings.default_model = default_model.or(fallback);
    settings.configured = true;
    settings.fallback_tier = tier;
    settings.classification_prompt = prompt;
    settings.classification_examples = examples;
    if settings.adaptive.adaptive {
        let state = live.state.upgrade().ok_or(DecisionError::Setup)?;
        result.facts = declarations(&state.config).map_err(Box::new)?.facts;
    }
    Ok(result)
}

fn isolated(
    live: &LiveStrategies,
    mut marker: DeploymentSpec,
    default_model: Option<String>,
) -> Result<(Snapshot, DeploymentSpec), DecisionError> {
    let rows = declared(live, &mut marker, default_model)?;
    let deployment = rows.markers.first().ok_or(DecisionError::NoDecision)?;
    let source = &live.registration.ports;
    let registration = StrategyRegistration {
        ports: Ports {
            embedder: Arc::clone(&source.embedder),
            classifier: source.classifier.clone(),
            capability: source.capability.clone(),
            clock: Arc::clone(&source.clock),
            sampler: source.sampler,
            plugins: BTreeMap::new(),
        },
        published: ArcSwap::from_pointee(Registries::default()),
        writes: Mutex::new(()),
    };
    if let Err(error) = registration.upsert(None, deployment, &rows.facts) {
        if matches!(error, RegistrationError::MissingComplexityDefault) {
            return Err(DecisionError::NoDecision);
        }
        return Err(DecisionError::Configuration(Box::new(error)));
    }
    Ok((registration.published.load_full(), marker))
}

fn keywords(
    live: &LiveStrategies,
    strategy: &ComplexityStrategy,
) -> Option<SemanticKeywordIndex<RouterRouteEmbedder>> {
    if strategy.turns.keyword_matching != KeywordMatching::Semantic {
        return None;
    }
    let embedder = Arc::clone(&live.registration.ports.embedder);
    SemanticKeywordIndex::new(&strategy.turns, &strategy.resolved.tiers, embedder)
        .inspect_err(|error| tracing::warn!(%error, "preview semantic keywords unavailable"))
        .ok()
}

impl ServerHook<'_> {
    async fn build_preview(
        &self,
        live: &Arc<LiveStrategies>,
        request: &Request,
    ) -> Result<(Snapshot, DeploymentSpec), DecisionError> {
        let shared = &self.state.shared;
        let owner = Arc::clone(live);
        let marker = DeploymentSpec {
            model_name: request.router_name.clone(),
            litellm_params: request.parameters(),
            // The database loader preserves literal strings in untrusted router parameters.
            model_info: JsonMap::from_iter([("db_model".to_owned(), Json::Bool(true))]),
            extra: JsonMap::new(),
        };
        let fallback = request.default_model.clone();
        shared
            .client
            .tracker
            .spawn_blocking(move || isolated(&owner, marker, fallback))
            .await
            .map_err(|_error| DecisionError::Setup)?
    }

    pub(crate) async fn preview(
        &self,
        request: &Request,
        mut kwargs: JsonMap,
    ) -> Result<Option<PreRoutingResponse>, DecisionError> {
        let shared = &self.state.shared;
        let live = shared.strategies.get().ok_or(DecisionError::Setup)?;
        let (strategies, row) = self.build_preview(live, request).await?;
        let mut random = make_rng::<StdRng>();
        let attempt = self.attempt(live, strategies, &mut random);
        let registry = &attempt.snapshot.strategies.complexity;
        let entry = registry
            .entries
            .get(&request.router_name)
            .and_then(|rows| rows.first())
            .ok_or(DecisionError::NoDecision)?;
        let messages: Vec<Message> =
            transcode(&kwargs.get("messages")).map_err(DecisionError::Messages)?;
        let call = HookCall {
            model: &request.router_name,
            request_kwargs: &mut kwargs,
            messages: Some(&messages),
            input: None,
            specific_deployment: false,
            request: &HookRequest::default(),
        };
        let index = keywords(live, &entry.strategy);
        let derived = Derived {
            semantic: index.as_ref().map(|value| -> &dyn Semantic { value }),
            baseline: None,
        };
        Box::pin(route(&attempt, &entry.strategy, Some(&row), call, derived))
            .await
            .map_err(Box::new)
            .map_err(DecisionError::Routing)
    }
}
