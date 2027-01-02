use super::super::{LiveStrategies, Message, Mutex, RouterRouteEmbedder};
use super::{
    Arc, DeploymentSpec, ErrorClass, HookCall, Json, JsonMap, PreRoutingResponse, ServerHook,
    internal, route, transcode,
};
use crate::routing::strategy_registration::{
    catalog::{CatalogError, catalog_config},
    gateway_classifiers::secret_reader,
};
use arc_swap::ArcSwap;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::{
    catalog_updates::catalog::DeploymentCatalog,
    complexity_placement_gates::vision::{CatalogVision, model_declares_vision_support},
    pre_routing_registry::Request as HookRequest,
    strategy_registration::{
        Ports, StrategyRegistration,
        complexity::gateway::TypesafeSecrets,
        declarations::{Declarations, Marker, declarations},
        error::RegistrationError,
        registry::Registries,
    },
    tier_definitions::checks::ClassifierKind,
};
use betterlite_server_inference::auto_router_preview::{
    Request, constraints::Kind, decision::DecisionError as Error,
};
use betterlite_server_management::list_api::problem::LocPart;
use betterlite_server_management::member_router_writes::body::{CONFIG_FIELD, object, text};
use rand::{make_rng, rngs::StdRng};
use std::collections::BTreeMap;
use tokio::sync::Semaphore;

type Snapshot = Arc<Registries<RouterRouteEmbedder>>;

// Stall detection reads raw function mappings, including calls with no OpenAI id.
pub(super) fn restore_calls(rows: &mut [ChatMessage], request: &Request) -> Result<(), ErrorClass> {
    if let Some(Json::List(original)) = request.body.get("messages") {
        for (row, raw) in rows.iter_mut().zip(original) {
            if let Some(calls) = object(Some(raw)).and_then(|fields| fields.get("tool_calls")) {
                let value = transcode(calls).map_err(internal)?;
                row.passthrough.insert("tool_calls".to_owned(), value);
            }
        }
    }
    Ok(())
}

fn construction(error: CatalogError) -> Error {
    match error {
        CatalogError::Config(source) => Error::Config(Box::new(source)),
        CatalogError::Worker(source) => Error::Worker(source),
        CatalogError::Registration(source) => Error::Configuration(Box::new(source)),
    }
}

pub(crate) fn declared(
    catalog: &DeploymentCatalog,
    live: &LiveStrategies,
    marker: &mut DeploymentSpec,
    default_model: Option<String>,
    secrets: TypesafeSecrets,
) -> Result<Declarations, Error> {
    // These constructor inputs have no config section. Keep them out of the config loader.
    let Some(Json::Object(fields)) = marker.litellm_params.get_mut(CONFIG_FIELD) else {
        return Err(Error::WrongKind);
    };
    let mut take = |key: &str| text(fields.shift_remove(key).as_ref()).map(str::to_owned);
    let fallback = take("default_model");
    let tier = take("fallback_tier");
    let prompt = take("classification_prompt");
    let examples = take("classification_examples");
    let config = catalog_config([&*marker]).map_err(construction)?;
    let mut result = declarations(&config).map_err(Box::new)?;
    let deployment = result.markers.first_mut().ok_or(Error::NoDecision)?;
    let Marker::Complexity(settings) = &mut deployment.marker else {
        return Err(Error::NoDecision);
    };
    // Registration requires a string. Placement reads presence from the request itself.
    settings.default_model = Some(default_model.or(fallback).unwrap_or_default());
    settings.configured = true;
    settings.typesafe = secrets;
    settings.fallback_tier = tier;
    settings.classification_prompt = prompt;
    settings.classification_examples = examples;
    if let Some(llm) = &settings.classifier.classifier_llm_config {
        settings.classifier_vision = supports_vision(live, catalog, &llm.model)?;
    }
    if settings.adaptive.adaptive {
        let current = catalog_config(&catalog.models).map_err(construction)?;
        result.facts = declarations(&current).map_err(Box::new)?.facts;
    }
    Ok(result)
}

fn supports_vision(
    live: &LiveStrategies,
    catalog: &DeploymentCatalog,
    model: &str,
) -> Result<bool, Error> {
    let state = live.state.upgrade().ok_or(Error::Missing)?;
    let costs = state.shared.model_cost.load();
    let vision = CatalogVision {
        catalog: &costs.catalog,
    };
    Ok(model_declares_vision_support(&vision, catalog, model))
}

fn isolated(
    catalog: &DeploymentCatalog,
    live: &LiveStrategies,
    mut marker: DeploymentSpec,
    default_model: Option<String>,
    secrets: TypesafeSecrets,
) -> Result<(Snapshot, DeploymentSpec), Error> {
    let rows = declared(catalog, live, &mut marker, default_model, secrets)?;
    let deployment = rows.markers.first().ok_or(Error::NoDecision)?;
    let source = &live.registration.ports;
    let registration = StrategyRegistration {
        ports: Ports {
            embedder: Arc::clone(&source.embedder),
            classifier: source.classifier.clone(),
            capability: source.capability.clone(),
            gateway: source.gateway.clone(),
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

async fn typesafe(hook: &ServerHook<'_>, request: &Request) -> Result<TypesafeSecrets, Error> {
    let Some(config) = request.jev.as_deref() else {
        return Ok(TypesafeSecrets::default());
    };
    // A saved preview has already replaced the inline configuration from the catalog.
    if config.api_base.is_some() && request.saved_model_id.is_none() {
        let path = [CONFIG_FIELD, "jev_classifier_config", "api_base"]
            .map(|field| LocPart::Field(field.to_owned()));
        return Err(Error::Fields(vec![(Vec::from(path), Kind::Value)]));
    }
    if config.deployment_name.is_some() || config.api_base.is_some() {
        return Ok(TypesafeSecrets::default());
    }
    let store = &hook.state.shared.live_secrets;
    secret_reader::snapshot(store, config.api_key.is_none(), hook.deadline)
        .await
        .map_err(|source| {
            Box::new(RegistrationError::Gateway {
                kind: ClassifierKind::Jev,
                source,
            })
        })
        .map_err(Error::Configuration)
}

async fn build(
    hook: &ServerHook<'_>,
    request: &Request,
    builds: Arc<Semaphore>,
    live: &Arc<LiveStrategies>,
    catalog: Arc<DeploymentCatalog>,
) -> Result<(Snapshot, DeploymentSpec), Error> {
    let permit = builds.acquire_owned().await.map_err(|_| Error::Missing)?;
    let secrets = typesafe(hook, request).await?;
    let owner = Arc::clone(live);
    let marker = DeploymentSpec {
        model_name: request.router_name.clone(),
        litellm_params: request.parameters(),
        // The database loader preserves literal strings in untrusted router parameters.
        model_info: JsonMap::from_iter([("db_model".to_owned(), Json::Bool(true))]),
        extra: JsonMap::new(),
    };
    let fallback = request.default_model.clone();
    let worker = hook.state.shared.client.tracker.spawn_blocking(move || {
        let _permit = permit;
        isolated(&catalog, &owner, marker, fallback, secrets)
    });
    worker.await?
}

pub(crate) async fn preview(
    hook: &ServerHook<'_>,
    request: &Request,
    mut kwargs: JsonMap,
    builds: Arc<Semaphore>,
) -> Result<Option<PreRoutingResponse>, Error> {
    let shared = &hook.state.shared;
    let live = shared.strategies.get().ok_or(Error::Missing)?;
    let mut random = make_rng::<StdRng>();
    let mut attempt = hook.attempt(live, &mut random);
    attempt.preview = Some(request);
    let catalog = Arc::clone(&attempt.snapshot.catalog);
    let (strategies, row) = build(hook, request, builds, live, catalog).await?;
    attempt.snapshot.strategies = strategies;
    let entries = &attempt.snapshot.strategies.complexity.entries;
    let rows = entries.get(&request.router_name).ok_or(Error::NoDecision)?;
    let entry = rows.first().ok_or(Error::NoDecision)?;
    let messages: Vec<Message> = transcode(&request.messages).map_err(Error::Messages)?;
    let call = HookCall {
        model: &request.router_name,
        request_kwargs: &mut kwargs,
        messages: Some(&messages),
        input: None,
        specific_deployment: false,
        request: &HookRequest::default(),
    };
    let decision = route(&attempt, &entry.strategy, Some(&row), call);
    let response = Box::pin(decision).await;
    response.map_err(|cause| Error::Routing(Box::new(cause)))
}
