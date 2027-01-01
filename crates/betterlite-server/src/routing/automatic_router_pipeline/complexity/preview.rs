use super::{
    Arc, DeploymentSpec, HookCall, Json, JsonMap, PreRoutingResponse, ServerHook, route, transcode,
};
use crate::{
    app::inference::router_calls::route_embedder::RouterRouteEmbedder,
    routing::strategy_registration::{
        LiveStrategies,
        catalog::{CatalogError, catalog_config},
    },
};
use arc_swap::ArcSwap;
use betterlite_prompts::message_content::Message;
use betterlite_router::{
    catalog_updates::catalog::DeploymentCatalog,
    complexity_placement_gates::vision::{CatalogVision, model_declares_vision_support},
    pre_routing_registry::Request as HookRequest,
    strategy_registration::{
        Ports, StrategyRegistration,
        declarations::{Declarations, Marker, declarations},
        registry::Registries,
    },
};
use betterlite_server_inference::auto_router_preview::{Request, decision::DecisionError};
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, object, text};
use rand::{make_rng, rngs::StdRng};
use std::{collections::BTreeMap, sync::Mutex};
use tokio::sync::Semaphore;

type Snapshot = Arc<Registries<RouterRouteEmbedder>>;

fn construction(error: CatalogError) -> DecisionError {
    match error {
        CatalogError::Config(source) => DecisionError::Config(Box::new(source)),
        CatalogError::Worker(source) => DecisionError::Worker(source),
        CatalogError::Registration(source) => DecisionError::Configuration(Box::new(source)),
    }
}

fn declared(
    catalog: &DeploymentCatalog,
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
    let config = catalog_config([&*marker]).map_err(construction)?;
    let mut result = declarations(&config).map_err(Box::new)?;
    let Some(deployment) = result.markers.first_mut() else {
        return Err(DecisionError::NoDecision);
    };
    let Marker::Complexity(settings) = &mut deployment.marker else {
        return Err(DecisionError::NoDecision);
    };
    // Registration requires a string, so reserve the empty name for absent preview placement.
    settings.default_model = Some(default_model.or(fallback).unwrap_or_default());
    settings.configured = true;
    settings.fallback_tier = tier;
    settings.classification_prompt = prompt;
    settings.classification_examples = examples;
    if let Some(llm) = &settings.classifier.classifier_llm_config {
        let state = live.state.upgrade().ok_or(DecisionError::Setup)?;
        let costs = state.shared.model_cost.load();
        let vision = CatalogVision {
            catalog: &costs.catalog,
        };
        settings.classifier_vision = model_declares_vision_support(&vision, catalog, &llm.model);
    }
    if settings.adaptive.adaptive {
        let current = catalog_config(&catalog.models).map_err(construction)?;
        result.facts = declarations(&current).map_err(Box::new)?.facts;
    }
    Ok(result)
}

fn isolated(
    catalog: &DeploymentCatalog,
    live: &LiveStrategies,
    mut marker: DeploymentSpec,
    default_model: Option<String>,
) -> Result<(Snapshot, DeploymentSpec), DecisionError> {
    let rows = declared(catalog, live, &mut marker, default_model)?;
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
    let built = registration.upsert(None, deployment, &rows.facts);
    drop(built.map_err(Box::new)?);
    Ok((registration.published.load_full(), marker))
}

// Only the classifier projection needs chat roles and typed content parts. Keep the wire mappings in kwargs.
fn project(kwargs: &JsonMap) -> Result<Vec<Message>, DecisionError> {
    let Some(Json::List(mut rows)) = kwargs.get("messages").cloned() else {
        return Ok(Vec::new());
    };
    rows.retain_mut(|row| {
        let Json::Object(fields) = row else {
            return false;
        };
        if !matches!(
            text(fields.get("role")),
            Some("user" | "system" | "developer" | "assistant" | "function" | "tool")
        ) {
            return false;
        }
        fields.retain(|name, _value| matches!(name.as_str(), "role" | "content"));
        if let Some(Json::List(parts)) = fields.get_mut("content") {
            parts.retain(|part| {
                object(Some(part))
                    .and_then(|block| text(block.get("type")))
                    .is_some()
            });
        }
        true
    });
    transcode(&rows).map_err(DecisionError::Messages)
}

impl ServerHook<'_> {
    async fn build_preview(
        &self,
        live: &Arc<LiveStrategies>,
        request: &Request,
        catalog: Arc<DeploymentCatalog>,
    ) -> Result<(Snapshot, DeploymentSpec), DecisionError> {
        static BUILDS: Semaphore = Semaphore::const_new(4);
        let shared = &self.state.shared;
        let permit = BUILDS
            .acquire()
            .await
            .map_err(|_closed| DecisionError::Setup)?;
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
            .spawn_blocking(move || {
                let _permit = permit;
                isolated(&catalog, &owner, marker, fallback)
            })
            .await?
    }

    pub(crate) async fn preview(
        &self,
        request: &Request,
        mut kwargs: JsonMap,
    ) -> Result<Option<PreRoutingResponse>, DecisionError> {
        let shared = &self.state.shared;
        let live = shared.strategies.get().ok_or(DecisionError::Setup)?;
        let catalog = self.router.catalog_snapshot();
        let (strategies, row) = self
            .build_preview(live, request, Arc::clone(&catalog))
            .await?;
        let mut random = make_rng::<StdRng>();
        let mut attempt = self.attempt(live, strategies, &mut random);
        attempt.snapshot.catalog = catalog;
        let registry = &attempt.snapshot.strategies.complexity;
        let entry = registry
            .entries
            .get(&request.router_name)
            .and_then(|rows| rows.first())
            .ok_or(DecisionError::NoDecision)?;
        let messages = project(&kwargs)?;
        let call = HookCall {
            model: &request.router_name,
            request_kwargs: &mut kwargs,
            messages: Some(&messages),
            input: None,
            specific_deployment: false,
            request: &HookRequest::default(),
        };
        Box::pin(route(&attempt, &entry.strategy, Some(&row), call, true))
            .await
            .map_err(Box::new)
            .map_err(DecisionError::Routing)
    }
}
